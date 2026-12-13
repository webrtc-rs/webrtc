//! TURN over a stream (TCP, or TLS over TCP): the framing of RFC 8656 §12.5 and RFC 6062, as a packet [`Conn`].
//!
//! A stream carries STUN messages and ChannelData messages back to back. Each tells its own length: a STUN message's
//! header (its first two bits 0b00) gives its attributes' length after the 20-byte header; a ChannelData message's
//! (0b01) gives its data's length after its 4-byte header, and on a stream the data is padded to a multiple of four
//! bytes. [`StreamConn`] reads one message at a time, without its padding, and pads what it writes, so the TURN client
//! (and, in tests, the server) use it as they would a UDP socket connected to the other end.

use std::net::SocketAddr;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::sync::Mutex;
use util::conn::Conn;

/// The largest message a stream may carry: a STUN message's 16-bit length plus its 20-byte header, which is more than
/// a ChannelData message with its padding.
const MAX_MESSAGE: usize = 20 + u16::MAX as usize;

/// A packet [`Conn`] over a stream to one peer, framed as TURN frames it (see the module's docs).
pub struct StreamConn<S> {
    reader: Mutex<ReadHalf<S>>,
    writer: Mutex<WriteHalf<S>>,
    local: SocketAddr,
    remote: SocketAddr,
}

impl<S: AsyncRead + AsyncWrite + Send + 'static> StreamConn<S> {
    /// `stream` connects `local` to `remote`.
    pub fn new(stream: S, local: SocketAddr, remote: SocketAddr) -> Self {
        let (reader, writer) = tokio::io::split(stream);
        Self {
            reader: Mutex::new(reader),
            writer: Mutex::new(writer),
            local,
            remote,
        }
    }
}

/// How long a message is in all, its padding included, from its first four bytes; `None` when they're neither STUN nor
/// ChannelData.
pub fn framed_len(header: [u8; 4]) -> Option<(usize, usize)> {
    let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
    match header[0] >> 6 {
        // STUN: a 20-byte header, then the attributes (already a multiple of four).
        0b00 => Some((20 + length, 20 + length)),
        // ChannelData: a 4-byte header, then the data, padded to four on a stream.
        0b01 => Some((4 + length, 4 + ((length + 3) & !3))),
        _ => None,
    }
}

impl<S: AsyncRead + AsyncWrite + Send + 'static> StreamConn<S> {
    async fn read_message(&self, buf: &mut [u8]) -> util::Result<usize> {
        let mut reader = self.reader.lock().await;
        let mut header = [0u8; 4];
        reader.read_exact(&mut header).await?;
        let (len, framed) = framed_len(header).ok_or_else(|| {
            util::Error::Other("a TURN stream carried neither STUN nor ChannelData".into())
        })?;
        if buf.len() < len {
            // Skip the rest of the message, so the next read starts at the next one.
            let rest = (framed - 4) as u64;
            let skipped =
                tokio::io::copy(&mut (&mut *reader).take(rest), &mut tokio::io::sink()).await?;
            if skipped != rest {
                return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
            }
            return Err(util::Error::ErrBufferShort);
        }
        buf[..4].copy_from_slice(&header);
        reader.read_exact(&mut buf[4..len]).await?;
        // Skip the padding.
        let mut padding = [0u8; 3];
        reader.read_exact(&mut padding[..framed - len]).await?;
        Ok(len)
    }

    async fn write_message(&self, buf: &[u8]) -> util::Result<usize> {
        if buf.len() < 4 || buf.len() > MAX_MESSAGE {
            return Err(util::Error::Other("not a TURN message".into()));
        }
        let mut header = [0u8; 4];
        header.copy_from_slice(&buf[..4]);
        let (len, framed) = framed_len(header)
            .ok_or_else(|| util::Error::Other("neither STUN nor ChannelData".into()))?;
        // ChannelData comes padded already from this crate's encoder (as pion's does, even for UDP), or not.
        if buf.len() != len && buf.len() != framed {
            return Err(util::Error::Other(
                "a TURN message's length doesn't match it".into(),
            ));
        }
        let mut writer = self.writer.lock().await;
        writer.write_all(buf).await?;
        writer.write_all(&[0u8; 3][..framed - buf.len()]).await?;
        writer.flush().await?;
        Ok(buf.len())
    }
}

#[async_trait]
impl<S: AsyncRead + AsyncWrite + Send + Sync + 'static> Conn for StreamConn<S> {
    async fn connect(&self, _addr: SocketAddr) -> util::Result<()> {
        Ok(())
    }

    async fn recv(&self, buf: &mut [u8]) -> util::Result<usize> {
        self.read_message(buf).await
    }

    async fn recv_from(&self, buf: &mut [u8]) -> util::Result<(usize, SocketAddr)> {
        Ok((self.read_message(buf).await?, self.remote))
    }

    async fn send(&self, buf: &[u8]) -> util::Result<usize> {
        self.write_message(buf).await
    }

    /// The stream goes to one peer: `target` is it (the TURN server), whatever it says.
    async fn send_to(&self, buf: &[u8], _target: SocketAddr) -> util::Result<usize> {
        self.write_message(buf).await
    }

    fn local_addr(&self) -> util::Result<SocketAddr> {
        Ok(self.local)
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        Some(self.remote)
    }

    async fn close(&self) -> util::Result<()> {
        let _ = self.writer.lock().await.shutdown().await;
        Ok(())
    }

    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync) {
        self
    }
}

/// A shared [`StreamConn`], as the TURN client and server take their connection.
pub fn stream_conn<S: AsyncRead + AsyncWrite + Send + Sync + 'static>(
    stream: S,
    local: SocketAddr,
    remote: SocketAddr,
) -> Arc<dyn Conn + Send + Sync> {
    Arc::new(StreamConn::new(stream, local, remote))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    /// STUN and ChannelData back to back on one stream, the ChannelData padded on the wire and not when read; a write
    /// that isn't a TURN message is refused.
    #[tokio::test]
    async fn messages_keep_their_bounds_and_channel_data_is_padded() {
        let (a, b) = tokio::io::duplex(4096);
        let left = StreamConn::new(a, addr(1), addr(2));
        let right = StreamConn::new(b, addr(2), addr(1));

        // A STUN binding request: type 0x0001, no attributes, the magic cookie and a transaction ID.
        let mut stun = vec![0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42];
        stun.extend_from_slice(&[7u8; 12]);
        // ChannelData on channel 0x4000 with 5 bytes: 3 bytes of padding follow on the wire, whether the caller padded it
        // (as `ChannelData::encode` does) or not.
        let data = [0x40, 0x00, 0x00, 0x05, 1, 2, 3, 4, 5];
        let padded = [0x40, 0x00, 0x00, 0x05, 1, 2, 3, 4, 5, 0, 0, 0];
        left.send_to(&stun, addr(9)).await.unwrap();
        left.send(&data).await.unwrap();
        left.send(&padded).await.unwrap();
        left.send(&stun).await.unwrap();

        let mut buf = [0u8; 64];
        let (n, from) = right.recv_from(&mut buf).await.unwrap();
        assert_eq!((&buf[..n], from), (&stun[..], addr(1)));
        let n = right.recv(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], &data[..]);
        let n = right.recv(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], &data[..], "padded by the caller, padded once");
        let n = right.recv(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], &stun[..], "the padding was skipped");

        assert!(
            left.send(&[0xc0, 0, 0, 0]).await.is_err(),
            "neither STUN nor ChannelData"
        );
        assert!(
            left.send(&[0x40, 0, 0, 9, 1]).await.is_err(),
            "a length that doesn't match"
        );
    }

    /// A message bigger than the buffer is an error, not a truncation, and the next message still arrives whole; one
    /// split across reads arrives whole.
    #[tokio::test]
    async fn short_buffers_and_split_reads() {
        let (a, mut b) = tokio::io::duplex(4096);
        let conn = StreamConn::new(a, addr(1), addr(2));
        let mut message = vec![0x40, 0x01, 0x00, 0x08];
        message.extend_from_slice(&[9u8; 8]);
        tokio::spawn(async move {
            b.write_all(&message[..3]).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            b.write_all(&message[3..]).await.unwrap();
            b.write_all(&message).await.unwrap();
            b.write_all(&[0x40, 0x02, 0x00, 0x01, 7, 0, 0, 0])
                .await
                .unwrap();
        });
        let mut buf = [0u8; 64];
        assert_eq!(conn.recv(&mut buf).await.unwrap(), 12);
        let mut small = [0u8; 8];
        assert!(matches!(
            conn.recv(&mut small).await,
            Err(util::Error::ErrBufferShort)
        ));
        let n = conn.recv(&mut buf).await.unwrap();
        assert_eq!(
            &buf[..n],
            &[0x40, 0x02, 0x00, 0x01, 7],
            "the short read skipped its whole message"
        );
    }

    /// A STUN message of the largest length is written; one byte more is refused.
    #[tokio::test]
    async fn the_largest_stun_message() {
        let (a, mut b) = tokio::io::duplex(1 << 18);
        let conn = StreamConn::new(a, addr(1), addr(2));
        let mut stun = vec![0u8; 20 + 65_532];
        stun[..4].copy_from_slice(&[0x00, 0x01, 0xff, 0xfc]);
        assert_eq!(conn.send(&stun).await.unwrap(), stun.len());
        let mut read = vec![0u8; stun.len()];
        b.read_exact(&mut read).await.unwrap();
        assert_eq!(read, stun);
        stun.push(0);
        assert!(conn.send(&stun).await.is_err());
    }

    #[test]
    fn the_framing_of_each_kind() {
        assert_eq!(framed_len([0x00, 0x01, 0x00, 0x08]), Some((28, 28)));
        assert_eq!(framed_len([0x40, 0x00, 0x00, 0x05]), Some((9, 12)));
        assert_eq!(framed_len([0x7f, 0xff, 0x00, 0x04]), Some((8, 8)));
        assert_eq!(framed_len([0x80, 0x00, 0x00, 0x00]), None);
    }
}
