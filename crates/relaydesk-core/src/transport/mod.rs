pub mod api_client;
pub mod lan;
pub mod ws_client;

use anyhow::{Context, Result, bail};
use bytes::{Bytes, BytesMut};
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use relaydesk_proto::{FRAME_HEADER_LEN, FrameType, MAX_FRAME_PAYLOAD, SessionMode, WireFrame};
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
    /// Buffered TCP frame reader that is 100% cancel-safe across `tokio::select!`.
    /// Partial header/payload bytes stay preserved in `buf` if `recv()` is dropped mid-frame
    /// (crucial for 64 KiB `FileTransferChunk` frames racing against timers or mouse events).
    Tcp {
        reader: OwnedReadHalf,
        buf: BytesMut,
    },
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
            Self::Tcp { reader, buf } => loop {
                if buf.len() >= FRAME_HEADER_LEN {
                    let frame_type = FrameType::try_from(buf[0])?;
                    let payload_len =
                        u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
                    if payload_len > MAX_FRAME_PAYLOAD {
                        bail!("incoming TCP frame exceeds max payload: {payload_len}");
                    }
                    let total_len = FRAME_HEADER_LEN + payload_len;
                    if buf.len() >= total_len {
                        let _ = buf.split_to(FRAME_HEADER_LEN);
                        let payload = buf.split_to(payload_len).freeze();
                        let frame = WireFrame::decode_payload(frame_type, payload)?;
                        return Ok(Some(frame));
                    }
                    let needed = total_len - buf.len();
                    if buf.capacity() < total_len {
                        buf.reserve(needed);
                    }
                }

                // Single cancel-safe `read_buf` call: dropping `recv()` inside `tokio::select!`
                // preserves every already-read byte inside `self.buf`.
                match reader.read_buf(buf).await {
                    Ok(0) => {
                        if buf.is_empty() {
                            return Ok(None);
                        }
                        bail!("tcp connection closed mid-frame ({} trailing bytes)", buf.len());
                    }
                    Ok(_) => {}
                    Err(e) => return Err(e).context("tcp read failed"),
                }
            },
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
            rx: FrameReceiver::Tcp {
                reader: rx,
                buf: BytesMut::with_capacity(8192),
            },
        }
    }
}

/// Unified session transport (dual video + control for desktop, or control-only for headless
/// terminal / file transfer) hiding whether traffic flows over LAN Direct TCP or VPS WSS Relay.
pub struct DualSessionTransport {
    pub kind: TransportKind,
    pub mode: SessionMode,
    pub video: Option<FrameChannel>,
    pub ctrl: FrameChannel,
}

#[cfg(test)]
mod tests {
    use super::*;
    use relaydesk_proto::ControlMsg;
    use tokio::net::{TcpListener, TcpStream};

    #[tokio::test]
    async fn tcp_frame_receiver_is_cancel_safe_across_select_for_large_file_chunks() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_fut = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut ch = FrameChannel::from_tcp(sock);
            // Send 8 x 64 KiB file chunks with tiny pauses to guarantee multi-segment TCP reads.
            for idx in 0..8u64 {
                let data = vec![(idx as u8).wrapping_mul(37).wrapping_add(11); 64 * 1024];
                ch.tx
                    .send(&WireFrame::Control(ControlMsg::FileTransferChunk {
                        id: 42,
                        offset: idx * 65536,
                        data,
                    }))
                    .await
                    .unwrap();
            }
            ch.tx.close().await;
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let mut ch = FrameChannel::from_tcp(client);
        let mut ticker = tokio::time::interval(std::time::Duration::from_micros(200));
        let mut received = 0u64;

        loop {
            tokio::select! {
                biased;
                _ = ticker.tick() => {
                    // Repeatedly cancels `ch.rx.recv()` mid-frame!
                }
                res = ch.rx.recv() => {
                    match res.expect("TCP recv must stay aligned after select cancellations") {
                        Some(WireFrame::Control(ControlMsg::FileTransferChunk { id, offset, data })) => {
                            assert_eq!(id, 42);
                            assert_eq!(offset, received * 65536);
                            assert_eq!(data.len(), 65536);
                            assert_eq!(data[0], (received as u8).wrapping_mul(37).wrapping_add(11));
                            received += 1;
                        }
                        Some(other) => panic!("unexpected frame: {other:?}"),
                        None => break,
                    }
                }
            }
        }
        server_fut.await.unwrap();
        assert_eq!(received, 8);
    }
}
