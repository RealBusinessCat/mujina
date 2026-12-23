// SPDX-License-Identifier: GPL-3.0-or-later

//! Noise NX transport for Stratum V2 over TCP.
//!
//! The client (initiator) runs the Noise NX handshake, then every SV2 frame
//! is encrypted and authenticated with ChaCha20-Poly1305. When an authority
//! public key is configured, the handshake also verifies the pool's static
//! key against it.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use stratum_core::codec_sv2::{
    Decoded, Decrypted, Handshake, InitiatorSent, NoiseDecoder, NoiseEncoder,
};
use stratum_core::framing_sv2::framing::SerializedFrame;
use stratum_core::noise_sv2::Initiator;
#[cfg(test)]
use stratum_core::noise_sv2::Responder;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};

use super::url::AuthorityKey;

/// Time allowed for the TCP connection.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Time allowed for the pool's handshake reply.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Largest decrypted frame payload accepted from a pool, in bytes.
///
/// Mining messages are small (an extended job with a large coinbase is a few
/// kilobytes). The SV2 header allows up to 16 MiB, so cap well below that to
/// bound memory a misbehaving pool can make us buffer (CWE-400).
pub const MAX_FRAME_PAYLOAD: usize = 1024 * 1024;

/// A frame received from the pool: its header and decrypted payload.
pub type Frame = SerializedFrame<Vec<u8>>;

/// Reading half of an encrypted SV2 connection.
pub struct Sv2Reader {
    reader: OwnedReadHalf,
    decoder: NoiseDecoder,
    state: Option<TransportDecryptState>,
}

/// Writing half of an encrypted SV2 connection.
pub struct Sv2Writer {
    writer: OwnedWriteHalf,
    encoder: NoiseEncoder,
    state: TransportEncryptState,
}

use stratum_core::codec_sv2::{TransportDecryptState, TransportEncryptState};

/// Connect to `address` and complete the Noise NX handshake as initiator.
pub async fn connect(
    address: &str,
    authority_key: Option<AuthorityKey>,
) -> Result<(Sv2Reader, Sv2Writer)> {
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(address))
        .await
        .map_err(|_| anyhow!("connection to {address} timed out"))?
        .with_context(|| format!("connection to {address} failed"))?;
    let _ = stream.set_nodelay(true);

    if authority_key.is_none() {
        tracing::warn!(
            pool = address,
            "No Stratum V2 authority public key configured; the pool's identity is not verified"
        );
    }
    let initiator = Initiator::new(authority_key.map(|k| k.0));
    handshake_initiator(stream, initiator).await
}

async fn handshake_initiator(
    stream: TcpStream,
    initiator: Box<Initiator>,
) -> Result<(Sv2Reader, Sv2Writer)> {
    let (mut reader, mut writer) = stream.into_split();
    let mut decoder = NoiseDecoder::new();
    let mut encoder = NoiseEncoder::new();

    let (first, handshake) = Handshake::initiator(initiator)
        .step_0()
        .map_err(|e| anyhow!("Noise handshake setup failed: {e:?}"))?;
    let bytes = encoder.encode_handshake(first);
    writer
        .write_all(bytes.as_ref())
        .await
        .context("failed to send Noise handshake")?;

    let reply = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        read_handshake_reply(&mut reader, &mut decoder),
    )
    .await
    .map_err(|_| anyhow!("Noise handshake timed out"))??;

    let transport = handshake.step_2(reply).map_err(|e| {
        anyhow!("Noise handshake failed (wrong authority key or invalid pool reply): {e:?}")
    })?;
    let (encrypt_state, decrypt_state) = transport.split();

    Ok((
        Sv2Reader {
            reader,
            decoder,
            state: Some(decrypt_state),
        },
        Sv2Writer {
            writer,
            encoder,
            state: encrypt_state,
        },
    ))
}

async fn read_handshake_reply(
    reader: &mut OwnedReadHalf,
    decoder: &mut NoiseDecoder,
) -> Result<[u8; stratum_core::noise_sv2::INITIATOR_EXPECTED_HANDSHAKE_MESSAGE_SIZE]> {
    loop {
        if let Decoded::Frame(msg) = decoder
            .next_handshake_frame::<InitiatorSent>()
            .map_err(|e| anyhow!("invalid Noise handshake reply: {e:?}"))?
        {
            return msg
                .payload()
                .try_into()
                .map_err(|_| anyhow!("Noise handshake reply has the wrong size"));
        }
        let n = reader
            .read(decoder.read_buf())
            .await
            .context("failed to read Noise handshake reply")?;
        if n == 0 {
            bail!("pool closed the connection during the Noise handshake");
        }
        decoder
            .advance(n)
            .map_err(|e| anyhow!("invalid Noise handshake reply: {e:?}"))?;
    }
}

/// Accept a connection as the pool side. Only used by the mock pool in tests.
#[cfg(test)]
pub async fn accept_as_pool(
    stream: TcpStream,
    responder: Box<Responder>,
) -> Result<(Sv2Reader, Sv2Writer)> {
    let (mut reader, mut writer) = stream.into_split();
    let mut decoder = NoiseDecoder::new();
    let mut encoder = NoiseEncoder::new();

    let first = loop {
        if let Decoded::Frame(msg) = decoder
            .next_handshake_frame::<Responder>()
            .map_err(|e| anyhow!("bad handshake: {e:?}"))?
        {
            break msg;
        }
        let n = reader.read(decoder.read_buf()).await?;
        if n == 0 {
            bail!("closed during handshake");
        }
        decoder
            .advance(n)
            .map_err(|e| anyhow!("bad handshake: {e:?}"))?;
    };
    let payload: [u8; stratum_core::noise_sv2::ELLSWIFT_ENCODING_SIZE] = first
        .payload()
        .try_into()
        .map_err(|_| anyhow!("bad handshake size"))?;
    let (reply, transport) = Handshake::responder(responder)
        .step_1(payload)
        .map_err(|e| anyhow!("handshake failed: {e:?}"))?;
    let bytes = encoder.encode_handshake(reply);
    writer.write_all(bytes.as_ref()).await?;
    let (encrypt_state, decrypt_state) = transport.split();
    Ok((
        Sv2Reader {
            reader,
            decoder,
            state: Some(decrypt_state),
        },
        Sv2Writer {
            writer,
            encoder,
            state: encrypt_state,
        },
    ))
}

impl Sv2Reader {
    /// Read and decrypt the next frame.
    ///
    /// Cancellation-safe: bytes are counted only after a read returns them,
    /// and the decryption state is put back whenever a frame is incomplete.
    pub async fn read_frame(&mut self) -> Result<Frame> {
        loop {
            let state = self
                .state
                .take()
                .ok_or_else(|| anyhow!("SV2 connection unusable after a decryption error"))?;
            match self
                .decoder
                .next_transport_frame(state)
                .map_err(|e| anyhow!("SV2 frame decryption failed: {e:?}"))?
            {
                Decrypted::Frame(mut frame, state) => {
                    self.state = Some(state);
                    if frame.payload().len() > MAX_FRAME_PAYLOAD {
                        bail!(
                            "SV2 frame payload of {} bytes exceeds the {} byte limit",
                            frame.payload().len(),
                            MAX_FRAME_PAYLOAD
                        );
                    }
                    let owned = frame.into_owned();
                    return Ok(owned);
                }
                Decrypted::Incomplete(state) => {
                    self.state = Some(state);
                }
            }

            let n = self
                .reader
                .read(self.decoder.read_buf())
                .await
                .context("SV2 connection read failed")?;
            if n == 0 {
                bail!("pool closed the SV2 connection");
            }
            self.decoder
                .advance(n)
                .map_err(|e| anyhow!("SV2 frame decoding failed: {e:?}"))?;
        }
    }
}

impl Sv2Writer {
    /// Encrypt and write one frame.
    pub async fn write_frame<F: stratum_core::codec_sv2::EncodableFrame>(
        &mut self,
        frame: F,
    ) -> Result<()> {
        let bytes = self
            .encoder
            .encode_transport(frame, &mut self.state)
            .map_err(|e| anyhow!("SV2 frame encoding failed: {e:?}"))?;
        self.writer
            .write_all(bytes.as_ref())
            .await
            .context("SV2 connection write failed")?;
        Ok(())
    }
}
