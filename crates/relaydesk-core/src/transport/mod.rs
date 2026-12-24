pub mod api_client;
pub mod lan;
pub mod ws_client;

use anyhow::{Context, Result, bail};
use bytes::{Bytes, BytesMut};
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use relaydesk_proto::{FRAME_HEADER_LEN, FrameType, MAX_FRAME_PAYLOAD, WireFrame};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};
use ws_client::TransportStream;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    LanDirect,
    RelayWss,
}

impl TransportKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::LanDirect => "LAN Direct",
            Self::RelayWss => "WSS Relay",
        }
    }
}

pub enum FrameSender {
    Ws(SplitSink<WebSocketStream<TransportStream>, Message>),
    Tcp(OwnedWriteHalf),
}

pub enum FrameReceiver {
    Ws(SplitStream<WebSocketStream<TransportStream>>),
    Tcp(OwnedReadHalf),
}

impl FrameSender {
    pub async fn send(&mut self, frame: &WireFrame) -> Result<()> {
        let encoded = frame.encode_bytes()?;
        match self {
            Self::Ws(sink) => {
                sink.send(Message::Binary(encoded))
                    .await
                    .context("ws send failed")?;
                // Explicitly flush so small control packets aren't buffered in rustls.
                sink.flush().await.context("ws flush failed")?;
            }
            Self::Tcp(writer) => {
                writer
                    .write_all(&encoded)
                    .await
                    .context("tcp write failed")?;
                writer.flush().await.context("tcp flush failed")?;
            }
        }
        Ok(())
    }

    pub async fn send_raw(&mut self, encoded: Bytes) -> Result<()> {
        match self {
            Self::Ws(sink) => {
                sink.send(Message::Binary(encoded))
                    .await
                    .context("ws send_raw failed")?;
                sink.flush().await.context("ws flush failed")?;
            }
            Self::Tcp(writer) => {
                writer
                    .write_all(&encoded)
                    .await
                    .context("tcp write_all failed")?;
                writer.flush().await.context("tcp flush failed")?;
            }
        }
        Ok(())
    }

    pub async fn close(&mut self) {
        match self {
            Self::Ws(sink) => {
                let _ = sink.close().await;
            }
            Self::Tcp(writer) => {
                let _ = writer.shutdown().await;
            }
        }
    }
}

impl FrameReceiver {
    pub async fn recv(&mut self) -> Result<Option<WireFrame>> {
        match self {
            Self::Ws(stream) => loop {
                match stream.next().await {
                    Some(Ok(Message::Binary(data))) => {
                        let frame = WireFrame::decode_bytes(data)?;
                        return Ok(Some(frame));
                    }
                    Some(Ok(Message::Close(_))) | None => return Ok(None),
                    Some(Ok(_)) => continue, // Ignore Ping/Pong/Text frames
                    Some(Err(e)) => return Err(e).context("ws recv failed"),
                }
            },
            Self::Tcp(reader) => {
                let mut hdr = [0u8; FRAME_HEADER_LEN];
                match reader.read_exact(&mut hdr).await {
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
                    Err(e) => return Err(e).context("tcp read header failed"),
                }
                let frame_type = FrameType::try_from(hdr[0])?;
                let payload_len =
                    u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
                if payload_len > MAX_FRAME_PAYLOAD {
                    bail!("incoming TCP frame exceeds max payload: {payload_len}");
                }
                let mut payload = BytesMut::zeroed(payload_len);
                reader
                    .read_exact(&mut payload)
                    .await
                    .context("tcp read payload failed")?;
                let frame = WireFrame::decode_payload(frame_type, payload.freeze())?;
                Ok(Some(frame))
            }
        }
    }
}

pub struct FrameChannel {
    pub tx: FrameSender,
    pub rx: FrameReceiver,
}

impl FrameChannel {
    pub fn from_ws(ws: WebSocketStream<TransportStream>) -> Self {
        let (tx, rx) = ws.split();
        Self {
            tx: FrameSender::Ws(tx),
            rx: FrameReceiver::Ws(rx),
        }
    }

    pub fn from_tcp(stream: tokio::net::TcpStream) -> Self {
        let _ = stream.set_nodelay(true);
        let (rx, tx) = stream.into_split();
        Self {
            tx: FrameSender::Tcp(tx),
            rx: FrameReceiver::Tcp(rx),
        }
    }
}

/// Unified dual-channel session transport (separate video and control channels)
/// hiding whether the session is running over LAN Direct TCP or VPS WSS Relay.
pub struct DualSessionTransport {
    pub kind: TransportKind,
    pub video: FrameChannel,
    pub ctrl: FrameChannel,
}
