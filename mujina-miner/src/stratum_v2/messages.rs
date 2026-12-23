// SPDX-License-Identifier: GPL-3.0-or-later

//! Typed Stratum V2 message send and receive.

use anyhow::{Result, anyhow};
use stratum_core::codec_sv2::MessageFrame;
use stratum_core::parsers_sv2::{AnyMessage, Mining};

use super::transport::{Frame, Sv2Reader, Sv2Writer};

/// A decoded message from the pool.
#[derive(Debug)]
pub enum PoolMessage<'a> {
    /// Mining protocol message.
    Mining(Mining<'a>),
    /// Common protocol message (SetupConnection replies, Reconnect, ...).
    Common(stratum_core::parsers_sv2::CommonMessages<'a>),
    /// Anything else, kept only for logging.
    Other(&'static str),
}

/// Parses a decrypted frame into a typed message.
pub fn parse_frame(frame: &mut Frame) -> Result<PoolMessage<'_>> {
    let header = frame.header();
    let payload = frame.payload();
    let msg = AnyMessage::try_from((header, payload))
        .map_err(|e| anyhow!("invalid SV2 message: {e:?}"))?;
    Ok(match msg {
        AnyMessage::Mining(m) => PoolMessage::Mining(m),
        AnyMessage::Common(m) => PoolMessage::Common(m),
        other => {
            let _ = other;
            PoolMessage::Other("unsupported message")
        }
    })
}

/// Reads the next typed message. The returned message borrows `frame`, so
/// the caller passes the frame storage in and gets the parsed view back.
pub async fn read_message(reader: &mut Sv2Reader, frame: &mut Frame) -> Result<()> {
    *frame = reader.read_frame().await?;
    Ok(())
}

/// Encodes and sends a mining or common protocol message.
pub async fn send_message<'a>(writer: &mut Sv2Writer, msg: AnyMessage<'a>) -> Result<()> {
    let frame = MessageFrame::try_from(msg).map_err(|e| anyhow!("SV2 encode failed: {e:?}"))?;
    writer.write_frame(frame).await
}
