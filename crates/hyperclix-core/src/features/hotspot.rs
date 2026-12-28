//! Remote phone hotspot control over `com.xiaomi.bluetooth:LyraAccountApService`.
//!
//! Uses the 5-layer BLE-capable RTM stack verified against Xiaomi HyperOS phones
//! without requiring Wi-Fi connectivity or spoofing `XiaomiPcManager.exe`:
//! - Logical open: `org.xconnect.lab` + 29-byte `UserInfo.capability` (field 5)
//! - Layer 0/1: `DataFrame { kind: Networking, slot: peer_local, encrypted: true }`
//! - Layer 2: `micont_rtm` 16-byte header (`[0x10, 0x00, msg_type, 0x10, len_be, 0*10]`)
//! - Layer 3: 4-byte `peer_channel_id` (big-endian, returned in `CreateChannelResp.field 2`)
//! - Layer 4: `TransHeaderV2` 8-byte header (`[0x82, 0x18, (8+len)_be, 0, 0, 0, 1]`)
//! - Layer 5: `NCMessageManager` command/response payloads

use crate::{
    Result,
    protocol::messages::lyra::encode_user_info_with_capability,
    session::{RtmChannel, RtmEvent, Session},
};
use anyhow::{Context, bail, ensure};
use std::{fmt, time::Duration};

pub const LYRA_AP_SERVICE: &str = "com.xiaomi.bluetooth:LyraAccountApService";
pub const LYRA_AP_TRUST: u32 = 16;

/// 29-byte capability descriptor sent in `UserInfo` field 5 (required by `LyraAccountApService`).
pub const DEFAULT_CAPABILITY: [u8; 29] = [
    0x01, 0x00, 0xff, 0xff, 0x00, 0x00, 0x00, 0x15, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04,
    0x00, 0x00, 0xff, 0x00, 0x00, 0x06, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x01,
];

const RTM_MSG_DATA: u8 = 1;
const RTM_MSG_CREATE_CHANNEL_CMD: u8 = 5;
const RTM_MSG_CREATE_CHANNEL_RESP: u8 = 6;
const RTM_HEADER_LEN: usize = 16;
const TRANS_V2_HEADER_LEN: usize = 8;

/// Hotspot credentials returned by the phone in response `230k`.
///
/// The `Debug` implementation redacts `password` so it is never accidentally written to logs.
#[derive(Clone, PartialEq, Eq)]
pub struct HotspotCredentials {
    pub status: u8,
    pub flags: [u8; 3],
    pub ssid: String,
    pub password: String,
}

impl fmt::Debug for HotspotCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HotspotCredentials")
            .field("status", &self.status)
            .field("flags", &self.flags)
            .field("ssid", &self.ssid)
            .field("password", &format_args!("<redacted len={}>", self.password.len()))
            .finish()
    }
}

/// Decoded `NCMessageManager` Layer 5 message from `LyraAccountApService`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NcMessage {
    /// `0x02 0x02` (`2201`): hotspot start acknowledgement (`0` = opening).
    Opening(u8),
    /// `0x02 0x03` (`230k`): hotspot active with credentials.
    HotspotReady(HotspotCredentials),
    /// `0x02 0x07` (`2703`): phone network status (`status = raw + 1`).
    PhoneNetStatus { raw: u8, status: u8 },
    /// Any other recognized envelope with an unhandled message type.
    Unknown { msg_type: [u8; 2], body_len: usize },
}

/// Encode Layer 2 (`micont_rtm`) 16-byte frame header + payload.
pub fn encode_rtm_frame(msg_type: u8, l3_body: &[u8]) -> Vec<u8> {
    let total_len = RTM_HEADER_LEN + l3_body.len();
    let mut out = Vec::with_capacity(total_len);
    out.push(0x10);
    out.push(0x00);
    out.push(msg_type);
    out.push(0x10);
    out.extend_from_slice(&(total_len as u16).to_be_bytes());
    out.extend_from_slice(&[0u8; 10]);
    out.extend_from_slice(l3_body);
    out
}

/// Decode Layer 2 (`micont_rtm`) header and return `(msg_type, body)`.
pub fn decode_rtm_frame(bytes: &[u8]) -> Result<(u8, &[u8])> {
    ensure!(
        bytes.len() >= RTM_HEADER_LEN,
        "RTM frame too short ({} bytes)",
        bytes.len()
    );
    ensure!(
        bytes[0] == 0x10 && bytes[3] == 0x10,
        "unexpected RTM frame magic: {:02x} {:02x}",
        bytes[0],
        bytes[3]
    );
    let declared_len = u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
    ensure!(
        declared_len >= RTM_HEADER_LEN && declared_len <= bytes.len(),
        "invalid RTM frame length {declared_len} (buffer len={})",
        bytes.len()
    );
    Ok((bytes[2], &bytes[RTM_HEADER_LEN..declared_len]))
}

fn write_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    while *pos < buf.len() {
        let byte = buf[*pos];
        *pos += 1;
        result |= u64::from(byte & 0x7f) << shift;
        if (byte & 0x80) == 0 {
            return Some(result);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

/// Encode `CreateChannelCmd` (`msg_type = 5`) protobuf payload.
///
/// Field 2 (`logi_conn_id`) is signed `int32` on the wire (10-byte two's-complement
/// varint when the MSB of `conn_id` is set).
pub fn encode_create_channel_cmd(local_ch: i32, conn_id: u32, channel_type: i32) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    if local_ch != 0 {
        out.push(0x08);
        write_varint(&mut out, local_ch as i64 as u64);
    }
    if conn_id != 0 {
        out.push(0x10);
        write_varint(&mut out, conn_id as i32 as i64 as u64);
    }
    if channel_type != 0 {
        out.push(0x18);
        write_varint(&mut out, channel_type as i64 as u64);
    }
    out
}

/// Decode `peer_channel_id` from `CreateChannelResp` (`msg_type = 6`) protobuf field 2.
pub fn decode_create_channel_resp(body: &[u8]) -> Result<u32> {
    let mut pos = 0;
    while pos < body.len() {
        let tag = read_varint(body, &mut pos).context("truncated CreateChannelResp tag")?;
        let field = tag >> 3;
        let wire = tag & 0x07;
        match wire {
            0 => {
                let val =
                    read_varint(body, &mut pos).context("truncated CreateChannelResp varint")?;
                if field == 2 {
                    return Ok(val as u32);
                }
            }
            1 => {
                ensure!(pos + 8 <= body.len(), "truncated CreateChannelResp fixed64");
                pos += 8;
            }
            2 => {
                let len = read_varint(body, &mut pos)
                    .context("truncated CreateChannelResp bytes len")?
                    as usize;
                ensure!(
                    pos + len <= body.len(),
                    "truncated CreateChannelResp bytes body"
                );
                pos += len;
            }
            5 => {
                ensure!(pos + 4 <= body.len(), "truncated CreateChannelResp fixed32");
                pos += 4;
            }
            _ => bail!("unsupported protobuf wire type {wire} in CreateChannelResp"),
        }
    }
    bail!("CreateChannelResp missing field 2 (peer_channel_id)")
}

/// Encode Layer 4 `TransHeaderV2` (8 bytes, unencrypted control/data packet).
pub fn encode_trans_header_v2(payload_len: usize) -> [u8; TRANS_V2_HEADER_LEN] {
    let total = (TRANS_V2_HEADER_LEN + payload_len) as u16;
    let total_be = total.to_be_bytes();
    [0x82, 0x18, total_be[0], total_be[1], 0x00, 0x00, 0x00, 0x01]
}

/// Encode Layer 3 (`peer_channel_id` BE) + Layer 4 (`TransHeaderV2`) + Layer 5 payload.
pub fn encode_data_l3(peer_channel_id: u32, app: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + TRANS_V2_HEADER_LEN + app.len());
    out.extend_from_slice(&peer_channel_id.to_be_bytes());
    out.extend_from_slice(&encode_trans_header_v2(app.len()));
    out.extend_from_slice(app);
    out
}

/// Decode Layer 3 + Layer 4 header and return `(peer_channel_id, app_payload)`.
pub fn decode_data_l3(l3_body: &[u8]) -> Result<(u32, &[u8])> {
    ensure!(
        l3_body.len() >= 4 + TRANS_V2_HEADER_LEN,
        "RTM data body too short ({} bytes)",
        l3_body.len()
    );
    let peer_ch = u32::from_be_bytes([l3_body[0], l3_body[1], l3_body[2], l3_body[3]]);
    let hdr = &l3_body[4..4 + TRANS_V2_HEADER_LEN];
    ensure!(
        hdr[0] == 0x82 && hdr[1] == 0x18,
        "unexpected TransHeaderV2 magic: {:02x} {:02x}",
        hdr[0],
        hdr[1]
    );
    let trans_len = u16::from_be_bytes([hdr[2], hdr[3]]) as usize;
    ensure!(
        trans_len >= TRANS_V2_HEADER_LEN && 4 + trans_len <= l3_body.len(),
        "invalid TransHeaderV2 length {trans_len} (l3 len={})",
        l3_body.len()
    );
    Ok((peer_ch, &l3_body[4 + TRANS_V2_HEADER_LEN..4 + trans_len]))
}

/// Encode `RequestPhoneNetStatus` (4 bytes).
pub fn encode_request_phone_net_status() -> [u8; 4] {
    [0x00, 0x06, 0x00, 0x00]
}

/// Encode `RequestStartHotspot` (7 bytes).
pub fn encode_request_start_hotspot(auto_hs: u8, band: u8) -> [u8; 7] {
    [0x00, 0x01, 0x00, 0x03, auto_hs, 0x00, band]
}

/// Decode Layer 5 `NCMessageManager` response bytes.
pub fn decode_nc_message(app: &[u8]) -> Result<NcMessage> {
    ensure!(
        app.len() >= 4,
        "NCMessage too short ({} bytes)",
        app.len()
    );
    let msg_type = [app[0], app[1]];
    let body_len = u16::from_be_bytes([app[2], app[3]]) as usize;
    ensure!(
        4 + body_len <= app.len(),
        "NCMessage body truncated: declared={body_len}, available={}",
        app.len() - 4
    );
    let body = &app[4..4 + body_len];
    match msg_type {
        [0x02, 0x02] => {
            ensure!(!body.is_empty(), "2201 Opening missing status byte");
            Ok(NcMessage::Opening(body[0]))
        }
        [0x02, 0x07] => {
            ensure!(!body.is_empty(), "2703 PhoneNetStatus missing status byte");
            let raw = body[0];
            Ok(NcMessage::PhoneNetStatus {
                raw,
                status: raw.saturating_add(1),
            })
        }
        [0x02, 0x03] => {
            ensure!(body.len() >= 6, "230k HotspotReady too short ({}B)", body.len());
            let status = body[0];
            let flags = [body[1], body[2], body[3]];
            let mut idx = 4;
            let ssid_len = body[idx] as usize;
            idx += 1;
            ensure!(
                idx + ssid_len < body.len(),
                "230k HotspotReady SSID truncated (len={ssid_len})"
            );
            let ssid = String::from_utf8(body[idx..idx + ssid_len].to_vec())
                .context("230k HotspotReady SSID is not valid UTF-8")?;
            idx += ssid_len;
            let pwd_len = body[idx] as usize;
            idx += 1;
            ensure!(
                idx + pwd_len <= body.len(),
                "230k HotspotReady password truncated (len={pwd_len})"
            );
            let password = String::from_utf8(body[idx..idx + pwd_len].to_vec())
                .context("230k HotspotReady password is not valid UTF-8")?;
            Ok(NcMessage::HotspotReady(HotspotCredentials {
                status,
                flags,
                ssid,
                password,
            }))
        }
        _ => Ok(NcMessage::Unknown { msg_type, body_len }),
    }
}

async fn open_ap_rtm_channel(session: &Session, timeout: Duration) -> Result<(RtmChannel, u32)> {
    let user_data = encode_user_info_with_capability(
        session.sdk_platform() as u32,
        "",
        &DEFAULT_CAPABILITY,
    );
    let mut channel = session
        .open_rtm_channel(LYRA_AP_SERVICE, LYRA_AP_TRUST, user_data, timeout)
        .await?;
    let create_cmd = encode_create_channel_cmd(1, channel.full(), 1);
    let create_frame = encode_rtm_frame(RTM_MSG_CREATE_CHANNEL_CMD, &create_cmd);
    if let Err(err) = channel.send(&create_frame).await {
        channel.close().await;
        return Err(err);
    }

    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            channel.close().await;
            bail!("timed out waiting for CreateChannelResp on {LYRA_AP_SERVICE}");
        }
        let ev = match tokio::time::timeout(remaining, channel.recv()).await {
            Ok(Some(ev)) => ev,
            Ok(None) => {
                bail!("RTM channel closed while waiting for CreateChannelResp");
            }
            Err(_) => {
                channel.close().await;
                bail!("timed out waiting for CreateChannelResp on {LYRA_AP_SERVICE}");
            }
        };
        match ev {
            RtmEvent::Data(raw) => {
                let (msg_type, body) = match decode_rtm_frame(&raw) {
                    Ok(parsed) => parsed,
                    Err(err) => {
                        tracing::debug!(target: "hotspot", "ignoring non-RTM frame: {err:#}");
                        continue;
                    }
                };
                if msg_type == RTM_MSG_CREATE_CHANNEL_RESP {
                    match decode_create_channel_resp(body) {
                        Ok(peer_ch) => return Ok((channel, peer_ch)),
                        Err(err) => {
                            channel.close().await;
                            return Err(err);
                        }
                    }
                }
            }
            RtmEvent::Closed(reason) => {
                bail!("RTM channel closed before CreateChannelResp: {reason}");
            }
        }
    }
}

impl Session {
    /// Query the peer phone's cellular/network status via `LyraAccountApService` (`2703`).
    pub async fn query_phone_net_status(&self, timeout: Duration) -> Result<u8> {
        let (mut channel, peer_ch) = open_ap_rtm_channel(self, timeout).await?;
        let app = encode_request_phone_net_status();
        let frame = encode_rtm_frame(RTM_MSG_DATA, &encode_data_l3(peer_ch, &app));
        let result = async {
            channel.send(&frame).await?;
            let deadline = tokio::time::Instant::now() + timeout;
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    bail!("timed out waiting for PhoneNetStatus (2703)");
                }
                let ev = tokio::time::timeout(remaining, channel.recv())
                    .await
                    .context("timed out waiting for PhoneNetStatus (2703)")?
                    .context("RTM channel closed before PhoneNetStatus")?;
                match ev {
                    RtmEvent::Data(raw) => {
                        let Ok((RTM_MSG_DATA, l3)) = decode_rtm_frame(&raw) else {
                            continue;
                        };
                        let Ok((_ch, app)) = decode_data_l3(l3) else {
                            continue;
                        };
                        if let Ok(NcMessage::PhoneNetStatus { status, .. }) = decode_nc_message(app)
                        {
                            return Ok(status);
                        }
                    }
                    RtmEvent::Closed(reason) => {
                        bail!("RTM channel closed while waiting for PhoneNetStatus: {reason}");
                    }
                }
            }
        }
        .await;
        channel.close().await;
        result
    }

    /// Remotely activate the peer phone's personal hotspot over BLE/LAN and retrieve its
    /// SSID and password (`RequestStartHotspot` -> `2201` -> `230k`).
    pub async fn request_start_hotspot(&self, timeout: Duration) -> Result<HotspotCredentials> {
        self.request_start_hotspot_with_options(0, 0, timeout).await
    }

    /// Remotely activate the peer phone's personal hotspot with explicit `auto_hs` and `band`.
    pub async fn request_start_hotspot_with_options(
        &self,
        auto_hs: u8,
        band: u8,
        timeout: Duration,
    ) -> Result<HotspotCredentials> {
        let (mut channel, peer_ch) = open_ap_rtm_channel(self, timeout).await?;
        let app = encode_request_start_hotspot(auto_hs, band);
        let frame = encode_rtm_frame(RTM_MSG_DATA, &encode_data_l3(peer_ch, &app));
        let result = async {
            channel.send(&frame).await?;
            tracing::info!(
                target: "hotspot",
                "[hotspot] sent RequestStartHotspot (auto_hs={auto_hs}, band={band}, peer_ch={peer_ch})"
            );
            let deadline = tokio::time::Instant::now() + timeout;
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    bail!("timed out waiting for hotspot credentials (230k)");
                }
                let ev = tokio::time::timeout(remaining, channel.recv())
                    .await
                    .context("timed out waiting for hotspot credentials (230k)")?
                    .context("RTM channel closed before hotspot credentials arrived")?;
                match ev {
                    RtmEvent::Data(raw) => {
                        let Ok((RTM_MSG_DATA, l3)) = decode_rtm_frame(&raw) else {
                            continue;
                        };
                        let Ok((_ch, app)) = decode_data_l3(l3) else {
                            continue;
                        };
                        match decode_nc_message(app) {
                            Ok(NcMessage::Opening(0)) => {
                                tracing::info!(
                                    target: "hotspot",
                                    "[hotspot] phone acknowledged start request (2201 status=0)"
                                );
                            }
                            Ok(NcMessage::Opening(status)) => {
                                bail!("phone rejected RequestStartHotspot (2201 status={status})");
                            }
                            Ok(NcMessage::HotspotReady(creds)) => {
                                tracing::info!(
                                    target: "hotspot",
                                    "[hotspot] received hotspot credentials: {creds:?}"
                                );
                                return Ok(creds);
                            }
                            Ok(other) => {
                                tracing::debug!(
                                    target: "hotspot",
                                    "[hotspot] ignoring NCMessage: {other:?}"
                                );
                            }
                            Err(err) => {
                                tracing::debug!(
                                    target: "hotspot",
                                    "[hotspot] ignoring undecodable NCMessage: {err:#}"
                                );
                            }
                        }
                    }
                    RtmEvent::Closed(reason) => {
                        bail!("RTM channel closed while waiting for hotspot credentials: {reason}");
                    }
                }
            }
        }
        .await;
        channel.close().await;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_create_channel_cmd_with_signed_negative_conn_id() {
        // full=3551104564 has MSB set, matching the exact wire bytes verified on hardware.
        let encoded = encode_create_channel_cmd(1, 3_551_104_564, 1);
        assert_eq!(hex::encode(encoded), "080110b49ca69dfdffffffff011801");
    }

    #[test]
    fn decodes_create_channel_resp_peer_channel_id() {
        // f1=1, f2=170, f4=1
        let body = [0x08, 0x01, 0x10, 0xaa, 0x01, 0x20, 0x01];
        assert_eq!(decode_create_channel_resp(&body).unwrap(), 170);
    }

    #[test]
    fn roundtrips_rtm_and_data_l3_frames() {
        let app = encode_request_start_hotspot(0, 0);
        let l3 = encode_data_l3(170, &app);
        let rtm = encode_rtm_frame(RTM_MSG_DATA, &l3);

        let (msg_type, decoded_l3) = decode_rtm_frame(&rtm).unwrap();
        assert_eq!(msg_type, RTM_MSG_DATA);
        let (peer_ch, decoded_app) = decode_data_l3(decoded_l3).unwrap();
        assert_eq!(peer_ch, 170);
        assert_eq!(decoded_app, &app);
    }

    #[test]
    fn decodes_2703_phone_net_status() {
        let raw = hex::decode("02070003020001").unwrap();
        assert_eq!(
            decode_nc_message(&raw).unwrap(),
            NcMessage::PhoneNetStatus { raw: 2, status: 3 }
        );
    }

    #[test]
    fn decodes_2201_opening_ack() {
        let raw = hex::decode("0202000100").unwrap();
        assert_eq!(decode_nc_message(&raw).unwrap(), NcMessage::Opening(0));
    }

    #[test]
    fn decodes_synthetic_230k_hotspot_ready_with_trailing_bytes() {
        let ssid = b"TestPhone_Hotspot";
        let pwd = b"pass1234";
        let extra = [0xAAu8; 21];
        let mut body = vec![2, 0x31, 0x02, 0x04, ssid.len() as u8];
        body.extend_from_slice(ssid);
        body.push(pwd.len() as u8);
        body.extend_from_slice(pwd);
        body.extend_from_slice(&extra);

        let mut app = vec![0x02, 0x03];
        app.extend_from_slice(&(body.len() as u16).to_be_bytes());
        app.extend_from_slice(&body);

        let NcMessage::HotspotReady(creds) = decode_nc_message(&app).unwrap() else {
            panic!("expected HotspotReady");
        };
        assert_eq!(creds.status, 2);
        assert_eq!(creds.flags, [0x31, 0x02, 0x04]);
        assert_eq!(creds.ssid, "TestPhone_Hotspot");
        assert_eq!(creds.password, "pass1234");
        assert!(!format!("{creds:?}").contains("pass1234"));
    }
}
