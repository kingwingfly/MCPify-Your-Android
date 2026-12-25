use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::Zeroizing;

use crate::pqc::{aes256_gcm_open, aes256_gcm_seal};
use crate::types::{PeerRole, RuleAction, RuntimeMode, VdInputEvent, VirtualDisplayInfo};

fn default_true() -> bool {
    true
}

pub const IPC_VERSION: u8 = 0x01;
pub const DIR_BRIDGE_TO_DAEMON: u8 = 0x01;
pub const DIR_DAEMON_TO_BRIDGE: u8 = 0x02;
pub const IPC_HEADER_LEN: usize = 10; // [1B ver][1B dir][8B seq_be]
pub const MIN_FRAME_LEN: usize = 26; // 10B header + 16B AES-GCM tag
pub const MAX_FRAME_LEN: usize = 1_048_576;

pub fn build_ipc_iv(ver: u8, dir: u8, seq: u64) -> [u8; 12] {
    let mut iv = [0u8; 12];
    iv[0] = ver;
    iv[1] = dir;
    iv[2] = 0x00;
    iv[3] = 0x00;
    iv[4..12].copy_from_slice(&seq.to_be_bytes());
    iv
}

pub fn build_ipc_aad(ver: u8, dir: u8, seq: u64) -> [u8; 10] {
    let mut aad = [0u8; 10];
    aad[0] = ver;
    aad[1] = dir;
    aad[2..10].copy_from_slice(&seq.to_be_bytes());
    aad
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifSubMsg {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    pub text: String,
    pub timestamp_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiRpcCmd {
    GetStatus,
    SetKillSwitch,
    ListRules,
    UpsertRule,
    DeleteRule,
    SubmitInboxNote,
    GetVdFrame,
    DestroyVd,
    VdInput,
    SetVdHumanLock,
    VdHumanRelease,
}

impl UiRpcCmd {
    /// Strict fail-closed per-peer IPC command allowlist:
    /// - `PeerRole::VdHost` (`io.local.vdhost`): VD frame/input/lock/release/destroy + read status only.
    /// - `PeerRole::Bridge` (`io.local.phonebridge`): config/kill-switch/rules/inbox/destroy + status only.
    pub const fn allowed_for(self, role: PeerRole) -> bool {
        match role {
            PeerRole::VdHost => matches!(
                self,
                Self::VdInput
                    | Self::SetVdHumanLock
                    | Self::VdHumanRelease
                    | Self::GetVdFrame
                    | Self::DestroyVd
                    | Self::GetStatus
            ),
            PeerRole::Bridge => matches!(
                self,
                Self::GetStatus
                    | Self::SetKillSwitch
                    | Self::ListRules
                    | Self::UpsertRule
                    | Self::DeleteRule
                    | Self::SubmitInboxNote
                    | Self::DestroyVd
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VdInputPayload {
    pub display_id: u32,
    pub event: VdInputEvent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetVdHumanLockPayload {
    pub display_id: u32,
    pub locked: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VdHumanReleasePayload {
    pub display_id: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetVdFramePayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_none_match_hash: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VdFrameRespData {
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_pkg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_label: Option<String>,
    #[serde(default)]
    pub blocked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default)]
    pub unchanged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jpeg_base64: Option<String>,
    #[serde(default)]
    pub human_locked: bool,
    #[serde(default)]
    pub human_yield_remaining_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub displays: Vec<VirtualDisplayInfo>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcMessage {
    Hello {
        daemon_ver: String,
        mode: RuntimeMode,
    },
    HelloAck {
        app_ver: String,
        flavor: String,
        bridge_uid: u32,
    },
    NotifPosted {
        req_id: String,
        key: String,
        package: String,
        app_label: String,
        conv_key: String,
        title: String,
        sender: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        category: Option<String>,
        #[serde(default)]
        is_group: bool,
        posted_at_ms: i64,
        #[serde(default)]
        messages: Vec<NotifSubMsg>,
    },
    NotifDecision {
        req_id: String,
        key: String,
        action: RuleAction,
    },
    ShareIngested {
        req_id: String,
        source_pkg: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        shared_at_ms: i64,
    },
    ShareAck {
        req_id: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        event_id: Option<i64>,
    },
    UiRpc {
        req_id: String,
        cmd: UiRpcCmd,
        #[serde(default)]
        payload: serde_json::Value,
    },
    UiRpcResp {
        req_id: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    VdStateEvent {
        #[serde(default)]
        active_displays: Vec<VirtualDisplayInfo>,
        #[serde(default = "default_true")]
        vd_bubble_enabled: bool,
        #[serde(default)]
        act_paused: bool,
        /// Optional map of `icon_sha256 -> base64(PNG)` sent ONLY to `PeerRole::VdHost` when changed.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        icons: BTreeMap<String, String>,
    },
}

/// Stateful AES-256-GCM Wire Protocol v1 codec enforcing strictly monotonic sequence numbers per direction.
pub struct IpcCodec {
    secret: Zeroizing<[u8; 32]>,
    tx_dir: u8,
    rx_dir: u8,
    next_tx_seq: u64,
    last_rx_seq: u64,
}

impl IpcCodec {
    pub fn new_daemon(secret: [u8; 32]) -> Self {
        Self {
            secret: Zeroizing::new(secret),
            tx_dir: DIR_DAEMON_TO_BRIDGE,
            rx_dir: DIR_BRIDGE_TO_DAEMON,
            next_tx_seq: 1,
            last_rx_seq: 0,
        }
    }

    pub fn new_bridge(secret: [u8; 32]) -> Self {
        Self {
            secret: Zeroizing::new(secret),
            tx_dir: DIR_BRIDGE_TO_DAEMON,
            rx_dir: DIR_DAEMON_TO_BRIDGE,
            next_tx_seq: 1,
            last_rx_seq: 0,
        }
    }

    pub fn next_tx_seq(&self) -> u64 {
        self.next_tx_seq
    }

    pub fn last_rx_seq(&self) -> u64 {
        self.last_rx_seq
    }

    /// Encodes `msg` into a complete length-prefixed Wire Protocol v1 frame:
    /// `[4B u32_be total_len][1B ver][1B dir][8B seq_be][ciphertext || 16B GCM tag]`.
    pub fn encode_frame(&mut self, msg: &IpcMessage) -> Result<Vec<u8>> {
        let seq = self.next_tx_seq;
        let next = seq
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("IPC tx sequence overflow"))?;
        let plaintext = serde_json::to_vec(msg).context("failed to serialize IpcMessage")?;
        let iv = build_ipc_iv(IPC_VERSION, self.tx_dir, seq);
        let aad = build_ipc_aad(IPC_VERSION, self.tx_dir, seq);
        let ct = aes256_gcm_seal(&self.secret, &iv, &aad, &plaintext)?;
        let total_len = IPC_HEADER_LEN + ct.len();
        if !(MIN_FRAME_LEN..=MAX_FRAME_LEN).contains(&total_len) {
            bail!("encoded IPC frame length {total_len} out of bounds [{MIN_FRAME_LEN}..={MAX_FRAME_LEN}]");
        }
        let mut frame = Vec::with_capacity(4 + total_len);
        frame.extend_from_slice(&(total_len as u32).to_be_bytes());
        frame.extend_from_slice(&aad);
        frame.extend_from_slice(&ct);
        self.next_tx_seq = next;
        Ok(frame)
    }

    /// Decodes a frame body (WITHOUT the leading 4-byte length prefix) and enforces strict sequence monotonicity.
    pub fn decode_frame(&mut self, frame_body: &[u8]) -> Result<IpcMessage> {
        let total_len = frame_body.len();
        if !(MIN_FRAME_LEN..=MAX_FRAME_LEN).contains(&total_len) {
            bail!("IPC frame length {total_len} out of bounds [{MIN_FRAME_LEN}..={MAX_FRAME_LEN}]");
        }
        let ver = frame_body[0];
        let dir = frame_body[1];
        if ver != IPC_VERSION {
            bail!("unsupported IPC version 0x{ver:02x}");
        }
        if dir != self.rx_dir {
            bail!("unexpected IPC direction 0x{dir:02x} (expected 0x{:02x})", self.rx_dir);
        }
        let seq = u64::from_be_bytes(frame_body[2..10].try_into().unwrap());
        if seq <= self.last_rx_seq {
            bail!(
                "non-monotonic IPC sequence {seq} (last accepted {})",
                self.last_rx_seq
            );
        }
        let iv = build_ipc_iv(ver, dir, seq);
        let aad = &frame_body[0..10];
        let ct = &frame_body[10..];
        let plain = aes256_gcm_open(&self.secret, &iv, aad, ct)
            .context("IPC AES-256-GCM decrypt/verify failed")?;
        let msg: IpcMessage =
            serde_json::from_slice(&plain).context("IPC JSON deserialization failed")?;
        self.last_rx_seq = seq;
        Ok(msg)
    }

    pub async fn write_message<W: AsyncWrite + Unpin>(
        &mut self,
        writer: &mut W,
        msg: &IpcMessage,
    ) -> Result<()> {
        let frame = self.encode_frame(msg)?;
        writer.write_all(&frame).await?;
        writer.flush().await?;
        Ok(())
    }

    pub async fn read_message<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<IpcMessage> {
        let mut len_buf = [0u8; 4];
        reader.read_exact(&mut len_buf).await?;
        let total_len = u32::from_be_bytes(len_buf) as usize;
        if !(MIN_FRAME_LEN..=MAX_FRAME_LEN).contains(&total_len) {
            bail!("incoming IPC frame length {total_len} out of bounds [{MIN_FRAME_LEN}..={MAX_FRAME_LEN}]");
        }
        let mut body = vec![0u8; total_len];
        reader.read_exact(&mut body).await?;
        self.decode_frame(&body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_v1_roundtrip_and_replay_rejection() {
        let secret = [0x42u8; 32];
        let mut daemon = IpcCodec::new_daemon(secret);
        let mut bridge = IpcCodec::new_bridge(secret);

        // Daemon -> Bridge Hello (dir=0x02, seq=1)
        let hello = IpcMessage::Hello {
            daemon_ver: "0.1.0".into(),
            mode: RuntimeMode::Root,
        };
        let frame1 = daemon.encode_frame(&hello).unwrap();
        let len1 = u32::from_be_bytes(frame1[0..4].try_into().unwrap()) as usize;
        assert_eq!(len1, frame1.len() - 4);
        assert_eq!(frame1[4], IPC_VERSION);
        assert_eq!(frame1[5], DIR_DAEMON_TO_BRIDGE);
        assert_eq!(u64::from_be_bytes(frame1[6..14].try_into().unwrap()), 1);

        let decoded = bridge.decode_frame(&frame1[4..]).unwrap();
        assert_eq!(decoded, hello);

        // Replaying frame1 must fail (seq=1 <= last_rx_seq=1)
        assert!(bridge.decode_frame(&frame1[4..]).is_err());

        // Bridge -> Daemon HelloAck (dir=0x01, seq=1)
        let ack = IpcMessage::HelloAck {
            app_ver: "0.1.0".into(),
            flavor: "root".into(),
            bridge_uid: 10220,
        };
        let frame2 = bridge.encode_frame(&ack).unwrap();
        assert_eq!(frame2[5], DIR_BRIDGE_TO_DAEMON);
        assert_eq!(daemon.decode_frame(&frame2[4..]).unwrap(), ack);

        // Wrong direction frame must fail
        assert!(bridge.decode_frame(&frame2[4..]).is_err());

        // Tampered AAD or ciphertext must fail
        let decision = IpcMessage::NotifDecision {
            req_id: "r1".into(),
            key: "0|pkg|1".into(),
            action: RuleAction::CaptureAndDismiss,
        };
        let mut frame3 = daemon.encode_frame(&decision).unwrap();
        let last_idx = frame3.len() - 1;
        frame3[last_idx] ^= 0x01;
        assert!(bridge.decode_frame(&frame3[4..]).is_err());

        // Phase 3B/3C VdStateEvent (Daemon -> Peer), strict PeerRole allowlists & typed UiRpc payloads
        assert!(UiRpcCmd::VdInput.allowed_for(PeerRole::VdHost));
        assert!(!UiRpcCmd::VdInput.allowed_for(PeerRole::Bridge));
        assert!(UiRpcCmd::SetVdHumanLock.allowed_for(PeerRole::VdHost));
        assert!(!UiRpcCmd::SetVdHumanLock.allowed_for(PeerRole::Bridge));
        assert!(UiRpcCmd::VdHumanRelease.allowed_for(PeerRole::VdHost));
        assert!(!UiRpcCmd::VdHumanRelease.allowed_for(PeerRole::Bridge));
        assert!(UiRpcCmd::GetVdFrame.allowed_for(PeerRole::VdHost));
        assert!(!UiRpcCmd::GetVdFrame.allowed_for(PeerRole::Bridge));
        assert!(UiRpcCmd::SetKillSwitch.allowed_for(PeerRole::Bridge));
        assert!(!UiRpcCmd::SetKillSwitch.allowed_for(PeerRole::VdHost));
        assert!(UiRpcCmd::DestroyVd.allowed_for(PeerRole::Bridge));
        assert!(UiRpcCmd::DestroyVd.allowed_for(PeerRole::VdHost));

        let mut icons = BTreeMap::new();
        icons.insert("deadbeef".to_string(), "iVBORw0KGgo=".to_string());
        let vd_evt = IpcMessage::VdStateEvent {
            active_displays: vec![VirtualDisplayInfo {
                active: true,
                name: "default".into(),
                display_id: Some(6),
                width: Some(1080),
                height: Some(2340),
                dpi: Some(440),
                foreground_pkg: Some("com.android.settings".into()),
                app_label: Some("设置".into()),
                icon_sha256: Some("deadbeef".into()),
                idle_timeout_secs: 600,
                allow_lockscreen_vd: false,
                human_locked: false,
                human_yield_remaining_ms: 0,
            }],
            vd_bubble_enabled: true,
            act_paused: false,
            icons,
        };
        let vd_json = serde_json::to_value(&vd_evt).unwrap();
        assert_eq!(vd_json["type"], "vd_state_event");
        assert_eq!(vd_json["vd_bubble_enabled"], true);
        assert_eq!(vd_json["active_displays"][0]["display_id"], 6);
        assert_eq!(vd_json["icons"]["deadbeef"], "iVBORw0KGgo=");
        let frame4 = daemon.encode_frame(&vd_evt).unwrap();
        assert_eq!(bridge.decode_frame(&frame4[4..]).unwrap(), vd_evt);

        let frame_req = GetVdFramePayload {
            display_id: Some(6),
            quality: Some(65),
            max_width: Some(480),
            if_none_match_hash: Some("hash123".into()),
        };
        let rpc_frame = IpcMessage::UiRpc {
            req_id: "r-frame".into(),
            cmd: UiRpcCmd::GetVdFrame,
            payload: serde_json::to_value(&frame_req).unwrap(),
        };
        assert_eq!(serde_json::to_value(&rpc_frame).unwrap()["cmd"], "get_vd_frame");
        let frame5 = bridge.encode_frame(&rpc_frame).unwrap();
        assert_eq!(daemon.decode_frame(&frame5[4..]).unwrap(), rpc_frame);

        let input_req = VdInputPayload {
            display_id: 6,
            event: VdInputEvent::Touch {
                action: crate::types::VdTouchAction::Move,
                x: 240.0,
                y: 512.5,
            },
        };
        let rpc_input = IpcMessage::UiRpc {
            req_id: "r-input".into(),
            cmd: UiRpcCmd::VdInput,
            payload: serde_json::to_value(&input_req).unwrap(),
        };
        assert_eq!(serde_json::to_value(&rpc_input).unwrap()["cmd"], "vd_input");
        let frame6 = bridge.encode_frame(&rpc_input).unwrap();
        assert_eq!(daemon.decode_frame(&frame6[4..]).unwrap(), rpc_input);

        let frame_resp = VdFrameRespData {
            active: true,
            display_id: Some(6),
            name: Some("default".into()),
            foreground_pkg: Some("com.android.settings".into()),
            app_label: Some("设置".into()),
            blocked: false,
            reason: None,
            unchanged: true,
            frame_hash: Some("hash123".into()),
            jpeg_base64: None,
            human_locked: false,
            human_yield_remaining_ms: 4800,
            displays: vec![],
        };
        let resp_val = serde_json::to_value(&frame_resp).unwrap();
        assert_eq!(resp_val["unchanged"], true);
        assert_eq!(resp_val["frame_hash"], "hash123");
        assert!(resp_val.get("jpeg_base64").is_none());

        let rpc_destroy = IpcMessage::UiRpc {
            req_id: "r-destroy".into(),
            cmd: UiRpcCmd::DestroyVd,
            payload: serde_json::json!({"all": true}),
        };
        assert_eq!(serde_json::to_value(&rpc_destroy).unwrap()["cmd"], "destroy_vd");
        let frame7 = bridge.encode_frame(&rpc_destroy).unwrap();
        assert_eq!(daemon.decode_frame(&frame7[4..]).unwrap(), rpc_destroy);
    }
}
