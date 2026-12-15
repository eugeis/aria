//! Minimal hand-rolled protobuf codec for the Google Cast channel protocol
//! (`CastMessage` / `DeviceAuthMessage` from chromium's `cast_channel.proto`).
//! The byte layout is verified against Google Home (2026) firmware: frames
//! built here are accepted by the device, and frames it sends (device-auth
//! reply, channel CLOSE) are parsed by this codec (tests use a real
//! captured frame).

use thiserror::Error;

/// Cast message namespaces.
pub const NS_RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
pub const NS_MEDIA: &str = "urn:x-cast:com.google.cast.media";
pub const NS_DEVICEAUTH: &str = "urn:x-cast:com.google.cast.tp.deviceauth";
pub const NS_CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
pub const NS_HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
pub const NS_MULTIZONE: &str = "urn:x-cast:com.google.cast.multizone";
/// The Default Media Receiver app id (what plays audio on a Google speaker).
pub const APP_MEDIA: &str = "CC1AD845";
/// Platform ids for messages to/from the receiver platform.
pub const SRC_SENDER0: &str = "sender-0";
pub const DST_RECEIVER0: &str = "receiver-0";

#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("truncated protobuf")]
    Truncated,
    #[error("malformed protobuf: {0}")]
    Malformed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CastMessage {
    pub source_id: String,
    pub destination_id: String,
    pub namespace: String,
    // `false` encodes the payload as field 6 (payload_utf8), `true` as field 7 (payload_binary).
    pub binary: bool,
    pub payload: Vec<u8>,
}

impl CastMessage {
    pub fn text(source_id: &str, destination_id: &str, namespace: &str, payload: &str) -> Self {
        Self {
            source_id: source_id.into(),
            destination_id: destination_id.into(),
            namespace: namespace.into(),
            binary: false,
            payload: payload.as_bytes().to_vec(),
        }
    }

    pub fn binary(source_id: &str, destination_id: &str, namespace: &str, payload: &[u8]) -> Self {
        Self {
            source_id: source_id.into(),
            destination_id: destination_id.into(),
            namespace: namespace.into(),
            binary: true,
            payload: payload.to_vec(),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 + self.payload.len());
        varint_field(&mut out, 1, 0); // protocol_version = CASTV2_1_0
        string_field(&mut out, 2, &self.source_id);
        string_field(&mut out, 3, &self.destination_id);
        string_field(&mut out, 4, &self.namespace);
        varint_field(&mut out, 5, u64::from(self.binary));
        if self.binary {
            bytes_field(&mut out, 7, &self.payload);
        } else {
            string_field(&mut out, 6, &String::from_utf8_lossy(&self.payload));
        }
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self, ProtoError> {
        let mut m = CastMessage {
            source_id: String::new(),
            destination_id: String::new(),
            namespace: String::new(),
            binary: false,
            payload: Vec::new(),
        };
        for f in walk(buf)? {
            match f.field {
                2 => m.source_id = f.utf8()?,
                3 => m.destination_id = f.utf8()?,
                4 => m.namespace = f.utf8()?,
                5 => m.binary = f.value() == 1,
                6 | 7 => m.payload = f.data.to_vec(),
                _ => {}
            }
        }
        Ok(m)
    }
}

/// The wire format: 4-byte big-endian length prefix + encoded CastMessage.
pub fn encode_frame(m: &CastMessage) -> Vec<u8> {
    let body = m.encode();
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    out
}

const MAX_FRAME: usize = 1 << 20;

/// Pull one complete frame from the buffer; `Ok(None)` when incomplete.
pub fn decode_frame(buf: &mut Vec<u8>) -> Result<Option<CastMessage>, ProtoError> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let len = u32::from_be_bytes(buf[0..4].try_into().unwrap()) as usize;
    if len > MAX_FRAME {
        return Err(ProtoError::Malformed(format!("frame too large: {len}")));
    }
    if buf.len() < 4 + len {
        return Ok(None);
    }
    let body = buf[4..4 + len].to_vec();
    buf.drain(..4 + len);
    Ok(Some(CastMessage::decode(&body)?))
}

/// `DeviceAuthMessage { challenge: AuthChallenge { sender_nonce, hash_algorithm: SHA256 } }` —
/// the first message a sender sends on a fresh channel.
pub fn auth_challenge(nonce: &[u8; 16]) -> Vec<u8> {
    let mut challenge = Vec::new();
    bytes_field(&mut challenge, 2, nonce);
    varint_field(&mut challenge, 3, 1);
    let mut out = Vec::new();
    bytes_field(&mut out, 1, &challenge);
    out
}

#[derive(Debug, PartialEq, Eq)]
pub enum AuthReply {
    Response { nonce: Vec<u8> },
    Error,
    Missing,
}

/// Parse the receiver's device-auth reply (`DeviceAuthMessage`).
pub fn parse_auth_response(device_auth: &[u8]) -> Result<AuthReply, ProtoError> {
    for f in walk(device_auth)? {
        match f.field {
            2 => {
                for g in walk(&f.data)? {
                    if g.field == 5 {
                        return Ok(AuthReply::Response {
                            nonce: g.data.clone(),
                        });
                    }
                }
                return Ok(AuthReply::Missing);
            }
            3 => return Ok(AuthReply::Error),
            _ => {}
        }
    }
    Ok(AuthReply::Missing)
}

struct Field {
    field: u32,
    data: Vec<u8>,
    vi: u64,
}

impl Field {
    fn utf8(&self) -> Result<String, ProtoError> {
        String::from_utf8(self.data.clone()).map_err(|_| ProtoError::Malformed("not utf8".into()))
    }
    fn value(&self) -> u64 {
        self.vi
    }
}

fn walk(buf: &[u8]) -> Result<Vec<Field>, ProtoError> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < buf.len() {
        let (tag, ni) = read_varint(&buf[i..])?;
        i += ni;
        let (field, wire) = ((tag >> 3) as u32, (tag & 7) as u32);
        if field == 0 {
            return Err(ProtoError::Malformed("field 0".into()));
        }
        let mut f = Field {
            field,
            data: Vec::new(),
            vi: 0,
        };
        match wire {
            0 => {
                let (v, ni) = read_varint(&buf[i..])?;
                f.vi = v;
                i += ni;
            }
            1 => {
                if i + 8 > buf.len() {
                    return Err(ProtoError::Truncated);
                }
                f.data = buf[i..i + 8].to_vec();
                i += 8;
            }
            2 => {
                let (ln, ni) = read_varint(&buf[i..])?;
                i += ni;
                let ln = ln as usize;
                if ln > buf.len() - i {
                    return Err(ProtoError::Truncated);
                }
                f.data = buf[i..i + ln].to_vec();
                i += ln;
            }
            5 => {
                if i + 4 > buf.len() {
                    return Err(ProtoError::Truncated);
                }
                f.data = buf[i..i + 4].to_vec();
                i += 4;
            }
            _ => return Err(ProtoError::Malformed(format!("wire {wire}"))),
        }
        out.push(f);
    }
    Ok(out)
}

fn read_varint(buf: &[u8]) -> Result<(u64, usize), ProtoError> {
    let mut v: u64 = 0;
    let mut shift = 0;
    let mut i = 0;
    loop {
        if i >= buf.len() {
            return Err(ProtoError::Truncated);
        }
        let b = buf[i];
        i += 1;
        v |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok((v, i));
        }
        shift += 7;
        if shift >= 70 {
            return Err(ProtoError::Malformed("varint too long".into()));
        }
    }
}

fn varint_field(out: &mut Vec<u8>, field: u32, v: u64) {
    out.push((field << 3) as u8);
    push_varint(out, v);
}

fn string_field(out: &mut Vec<u8>, field: u32, s: &str) {
    bytes_field(out, field, s.as_bytes());
}

fn bytes_field(out: &mut Vec<u8>, field: u32, b: &[u8]) {
    out.push(((field << 3) | 2) as u8);
    push_varint(out, b.len() as u64);
    out.extend_from_slice(b);
}

fn push_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

#[cfg(test)]
pub(crate) fn parse_auth_challenge(device_auth: &[u8]) -> Option<Vec<u8>> {
    for f in walk(device_auth).ok()? {
        if f.field == 1 {
            for g in walk(&f.data).ok()? {
                if g.field == 2 {
                    return Some(g.data.clone());
                }
            }
        }
    }
    None
}

#[cfg(test)]
pub(crate) fn mock_auth_response(nonce: &[u8]) -> Vec<u8> {
    let mut resp = Vec::new();
    bytes_field(&mut resp, 1, &[0u8; 8]);
    bytes_field(&mut resp, 2, &[0x30, 0x82]);
    bytes_field(&mut resp, 5, nonce);
    varint_field(&mut resp, 6, 1);
    let mut dam = Vec::new();
    bytes_field(&mut dam, 2, &resp);
    dam
}

/// (diag) Top-level fields of `buf` as (field_number, data_len, varint_value).
#[cfg(feature = "diag")]
pub(crate) fn inspect(buf: &[u8]) -> Result<Vec<(u32, usize, u64)>, ProtoError> {
    Ok(walk(buf)?
        .into_iter()
        .map(|f| (f.field, f.data.len(), f.vi))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn decodes_real_close_frame_from_2026_speaker() {
        // Frame captured off the wire from a real Google Home (2026): the
        // channel-close the device sends a sender it will not accept.
        let mut raw = hex(concat!(
            "000000700800",
            "12087265636569766572",
            "1a2433353635393931612d643732322d346363642d383938652d653132616630663765333935",
            "222875726e3a782d636173743a636f6d2e676f6f676c652e636173742e74702e636f6e6e656374696f6e",
            "2800",
            "32107b2274797065223a22434c4f5345227d",
        ));
        let m = decode_frame(&mut raw).unwrap().unwrap();
        assert_eq!(m.source_id, "receiver");
        assert_eq!(m.destination_id, "3565991a-d722-4ccd-898e-e12af0f7e395");
        assert_eq!(m.namespace, NS_CONNECTION);
        assert!(!m.binary);
        assert_eq!(m.payload, b"{\"type\":\"CLOSE\"}");
        assert!(raw.is_empty());
    }

    #[test]
    fn challenge_roundtrip() {
        let nonce = [0x5au8; 16];
        let payload = auth_challenge(&nonce);
        let f = walk(&payload).unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].field, 1);
        let c = walk(&f[0].data).unwrap();
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].field, 2);
        assert_eq!(c[0].data, nonce);
        assert_eq!(c[1].field, 3);
        assert_eq!(c[1].vi, 1);
    }

    #[test]
    fn castmessage_text_roundtrip() {
        let m = CastMessage::text(
            "sender-0",
            "receiver",
            NS_RECEIVER,
            "{\"requestId\":1,\"type\":\"GetStatus\"}",
        );
        let dec = CastMessage::decode(&m.encode()).unwrap();
        assert_eq!(dec, m);
    }

    #[test]
    fn castmessage_binary_roundtrip_multi_byte_varint() {
        let big = vec![0xABu8; 300];
        let m = CastMessage::binary("sender-0", "receiver-0", NS_DEVICEAUTH, &big);
        let dec = CastMessage::decode(&m.encode()).unwrap();
        assert_eq!(dec, m);
        let frame = encode_frame(&m);
        assert_eq!(
            u32::from_be_bytes(frame[0..4].try_into().unwrap()),
            frame.len() as u32 - 4
        );
        let dec2 = decode_frame(&mut frame.clone()).unwrap().unwrap();
        assert_eq!(dec2, m);
    }

    #[test]
    fn decode_frame_partial_then_complete() {
        let m = CastMessage::text("a", "b", "c", "d");
        let full = encode_frame(&m);
        let tail = full[full.len() - 2..].to_vec();
        let mut buf = full;
        buf.truncate(buf.len() - 2);
        assert_eq!(decode_frame(&mut buf).unwrap(), None);
        buf.extend_from_slice(&tail);
        assert_eq!(decode_frame(&mut buf).unwrap().unwrap(), m);
    }

    #[test]
    fn parse_auth_response_echo_and_error() {
        let nonce = [7u8; 16];
        match parse_auth_response(&mock_auth_response(&nonce)).unwrap() {
            AuthReply::Response { nonce: n } => assert_eq!(n, nonce),
            other => panic!("unexpected {other:?}"),
        }
        let mut dam = Vec::new();
        let mut err = Vec::new();
        varint_field(&mut err, 1, 0);
        bytes_field(&mut dam, 3, &err);
        assert_eq!(parse_auth_response(&dam).unwrap(), AuthReply::Error);
    }
}
