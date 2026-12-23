use serde::{Deserialize, Serialize};

/// Messages sent from client to daemon
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ClientMessage {
    /// Attach to the session with terminal size
    Attach { cols: u16, rows: u16 },

    /// Input data from client's terminal
    Input(Vec<u8>),

    /// Terminal was resized
    Resize { cols: u16, rows: u16 },

    /// Client is detaching
    Detach,
}

/// Messages sent from daemon to client
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DaemonMessage {
    /// Successfully attached
    Attached,

    /// Output data from PTY
    Output(Vec<u8>),

    /// Replay of buffered history is starting (client should suppress rendering)
    ReplayStart,

    /// Replay of buffered history is complete (client should resume rendering)
    ReplayEnd,

    /// Child process exited
    ChildExited { code: Option<i32> },

    /// Error occurred
    Error(String),
}

/// How a message's payload is encoded. A daemon runs for as long as its session, so a
/// newer client has to speak what the daemon was built with.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Wire {
    /// Daemons built before May 2026.
    Json,
    Bincode,
}

/// Encode a message for wire transmission, length-prefixed, as this version does.
pub fn encode_message<T: Serialize>(msg: &T) -> anyhow::Result<Vec<u8>> {
    encode_for(Wire::Bincode, msg)
}

/// Encode a message for a daemon that speaks WIRE.
pub fn encode_for<T: Serialize>(wire: Wire, msg: &T) -> anyhow::Result<Vec<u8>> {
    let payload = match wire {
        Wire::Json => serde_json::to_vec(msg)?,
        Wire::Bincode => bincode::serde::encode_to_vec(msg, bincode::config::standard())?,
    };
    let len = payload.len() as u32;
    let mut buf = len.to_be_bytes().to_vec();
    buf.extend(payload);
    Ok(buf)
}

/// Decode a length-prefixed message from a buffer, in either encoding: JSON spells a
/// message as an object or a string, and bincode starts with its small variant number.
/// Returns (message, bytes_consumed) or None if incomplete
pub fn decode_message<T: for<'de> Deserialize<'de>>(
    buf: &[u8],
) -> anyhow::Result<Option<(T, usize)>> {
    if buf.len() < 4 {
        return Ok(None);
    }

    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let total = 4 + len;

    if buf.len() < total {
        return Ok(None);
    }

    let payload = &buf[4..total];
    let msg = match payload.first() {
        Some(b'{' | b'"') => serde_json::from_slice(payload)?,
        _ => bincode::serde::decode_from_slice(payload, bincode::config::standard())?.0,
    };
    Ok(Some((msg, total)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_encodings_decode() {
        for wire in [Wire::Json, Wire::Bincode] {
            let messages = [
                DaemonMessage::Attached,
                DaemonMessage::Output(b"{\"\x00\x1b".to_vec()),
                DaemonMessage::ReplayStart,
                DaemonMessage::ReplayEnd,
                DaemonMessage::ChildExited { code: Some(7) },
                DaemonMessage::Error("no".into()),
            ];
            for msg in messages {
                let bytes = encode_for(wire, &msg).unwrap();
                let (decoded, used) = decode_message::<DaemonMessage>(&bytes).unwrap().unwrap();
                assert_eq!(used, bytes.len());
                assert_eq!(format!("{decoded:?}"), format!("{msg:?}"));
            }
        }
    }
}
