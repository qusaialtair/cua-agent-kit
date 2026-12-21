// SPDX-License-Identifier: MIT

pub mod client;
pub mod server;

pub use client::BodyClient;
pub use server::BrainServer;

/// Maximum UTF-8 JSON control frame size (64 KiB).
pub const MAX_CONTROL_FRAME_BYTES: usize = 65_536;

/// Fixed little-endian binary frame header: `[u64 observation_epoch][u32 width][u32 height]`.
pub const BINARY_FRAME_HEADER_BYTES: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BinaryFrame {
    pub observation_epoch: u64,
    pub width: u32,
    pub height: u32,
    pub payload: Vec<u8>,
}

impl BinaryFrame {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(BINARY_FRAME_HEADER_BYTES + self.payload.len());
        out.extend_from_slice(&self.observation_epoch.to_le_bytes());
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        out.extend_from_slice(&self.payload);
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < BINARY_FRAME_HEADER_BYTES {
            return None;
        }
        let epoch = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
        let width = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
        let height = u32::from_le_bytes(bytes[12..16].try_into().ok()?);
        Some(Self {
            observation_epoch: epoch,
            width,
            height,
            payload: bytes[BINARY_FRAME_HEADER_BYTES..].to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_frame_header_round_trips() {
        let frame = BinaryFrame {
            observation_epoch: 99,
            width: 1280,
            height: 720,
            payload: vec![1, 2, 3, 4, 5],
        };
        let encoded = frame.encode();
        assert_eq!(encoded.len(), BINARY_FRAME_HEADER_BYTES + 5);
        assert_eq!(BinaryFrame::decode(&encoded).unwrap(), frame);
        assert!(BinaryFrame::decode(&[0u8; 8]).is_none());
    }
}
