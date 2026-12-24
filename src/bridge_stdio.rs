// SPDX-License-Identifier: Apache-2.0

//! OwO-signed `--bridge-stdio` relay helper (`owo-osrsd --bridge-stdio --socket <path>`):
//! connects outbound-only to `owod.sock` via `owo-ctl` verified peer auth and relays
//! `u32 BE` length-prefixed JSON frames 1:1 over anonymous `stdin`/`stdout` pipes
//! (`MAX_FRAME_BYTES` and `MAX_JSON_DEPTH` enforced, zero side sockets, zero TCP).

use std::io;
use std::path::Path;

use owo_ctl::error::CtlError;
use owo_ctl::peer::{PeerAuthPolicy, VerifiedPeer};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;

use crate::daemon::{
    MAX_FRAME_BYTES, MAX_JSON_DEPTH, connect_verified_async, default_peer_auth_policy_async,
    reverify_post_hello_peer_async,
};
use crate::error::DaemonError;

/// Cancel-safe exact-boundary `u32 BE` raw JSON frame reader preserving payload bytes 1:1.
pub struct RawFrameReader {
    header: [u8; 4],
    header_pos: usize,
    body: Vec<u8>,
    body_pos: usize,
}

impl Default for RawFrameReader {
    fn default() -> Self {
        Self::new()
    }
}

impl RawFrameReader {
    #[must_use]
    pub fn new() -> Self {
        Self {
            header: [0u8; 4],
            header_pos: 0,
            body: Vec::new(),
            body_pos: 0,
        }
    }

    /// Reads the next validated `u32 BE` JSON frame payload, returning `Ok(None)` on clean EOF.
    pub async fn next_frame<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
    ) -> Result<Option<Vec<u8>>, DaemonError> {
        loop {
            if self.header_pos < 4 {
                let n = reader.read(&mut self.header[self.header_pos..]).await?;
                if n == 0 {
                    if self.header_pos == 0 {
                        return Ok(None);
                    }
                    return Err(DaemonError::Io(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated u32 BE frame header at EOF",
                    )));
                }
                self.header_pos += n;
                if self.header_pos < 4 {
                    continue;
                }
                let word = u32::from_be_bytes(self.header);
                let len = match owo_ctl::codec::validate_frame_len(word, MAX_FRAME_BYTES) {
                    Ok(len) => len,
                    Err(err) => {
                        self.header_pos = 0;
                        return Err(err.into());
                    }
                };
                self.body.resize(len, 0);
                self.body_pos = 0;
            }

            let n = reader.read(&mut self.body[self.body_pos..]).await?;
            if n == 0 {
                return Err(DaemonError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated JSON frame body at EOF",
                )));
            }
            self.body_pos += n;
            if self.body_pos == self.body.len() {
                let payload = std::mem::take(&mut self.body);
                self.header_pos = 0;
                self.body_pos = 0;
                validate_raw_json_payload(&payload)?;
                return Ok(Some(payload));
            }
        }
    }
}

fn validate_raw_json_payload(payload: &[u8]) -> Result<(), DaemonError> {
    if payload.is_empty() {
        return Err(CtlError::InvalidFrame("zero-length payload is forbidden".into()).into());
    }
    if matches!(payload.last(), Some(b'\n' | b'\r')) {
        return Err(
            CtlError::InvalidFrame("trailing CR/LF is forbidden on wire frames".into()).into(),
        );
    }
    let _ = std::str::from_utf8(payload)
        .map_err(|err| CtlError::InvalidUtf8(format!("invalid UTF-8 payload: {err}")))?;
    owo_ctl::codec::check_json_depth(payload, MAX_JSON_DEPTH)?;
    Ok(())
}

/// Writes a validated `u32 BE` length-prefixed raw JSON frame and flushes immediately.
pub async fn write_raw_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
) -> Result<(), DaemonError> {
    let len = u32::try_from(payload.len()).map_err(|_| CtlError::FrameTooLarge {
        len: payload.len(),
        max: MAX_FRAME_BYTES,
    })?;
    let _ = owo_ctl::codec::validate_frame_len(len, MAX_FRAME_BYTES)?;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

/// Relays validated `u32 BE` length-prefixed JSON frames 1:1 between `stdin`/`stdout` and a
/// connected `owod` Unix stream until either side closes cleanly or an error occurs.
pub async fn relay_stdio_streams<R, W>(
    mut stdin: R,
    mut stdout: W,
    mut sock: UnixStream,
    peer_ctx: Option<(&VerifiedPeer, &PeerAuthPolicy)>,
) -> Result<(), DaemonError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut stdin_reader = RawFrameReader::new();
    let mut sock_reader = RawFrameReader::new();
    let mut reverified_post_hello = false;

    loop {
        tokio::select! {
            biased;
            in_res = stdin_reader.next_frame(&mut stdin) => {
                let Some(payload) = in_res? else {
                    let _ = sock.shutdown().await;
                    return Ok(());
                };
                write_raw_frame(&mut sock, &payload).await?;
            }
            sock_res = sock_reader.next_frame(&mut sock) => {
                let Some(payload) = sock_res? else {
                    let _ = stdout.flush().await;
                    return Ok(());
                };
                // On the first response frame from owod (the `hello` reply), complete cold-launchd
                // peer re-verification before forwarding anything back to the Java bridge.
                if !reverified_post_hello {
                    if let Some((initial_peer, policy)) = peer_ctx {
                        let _ = reverify_post_hello_peer_async(&sock, initial_peer, policy).await?;
                    }
                    reverified_post_hello = true;
                }
                write_raw_frame(&mut stdout, &payload).await?;
            }
        }
    }
}

/// Runs `owo-osrsd --bridge-stdio` connecting outbound-only to `socket_path` with the
/// build-appropriate `owo-ctl` peer-auth policy.
pub async fn run_bridge_stdio(socket_path: &Path) -> Result<(), DaemonError> {
    let policy = default_peer_auth_policy_async().await?;
    run_bridge_stdio_with_policy(socket_path, policy).await
}

/// Runs `owo-osrsd --bridge-stdio` with an explicit [`PeerAuthPolicy`].
pub async fn run_bridge_stdio_with_policy(
    socket_path: &Path,
    policy: PeerAuthPolicy,
) -> Result<(), DaemonError> {
    owo_ctl::transport::validate_socket_path(socket_path)?;
    let (sock, peer) = connect_verified_async(socket_path, &policy).await?;
    relay_stdio_streams(
        tokio::io::stdin(),
        tokio::io::stdout(),
        sock,
        Some((&peer, &policy)),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[tokio::test]
    async fn relay_forwards_u32_be_json_frames_bidirectionally_and_exits_on_eof()
    -> Result<(), Box<dyn std::error::Error>> {
        let (mut fake_stdin_tx, fake_stdin_rx) = duplex(8192);
        let (fake_stdout_tx, mut fake_stdout_rx) = duplex(8192);
        let (sock_bridge, mut sock_server) = UnixStream::pair()?;

        let relay = tokio::spawn(async move {
            relay_stdio_streams(fake_stdin_rx, fake_stdout_tx, sock_bridge, None).await
        });

        // Bridge -> owod
        let req_bytes = br#"{"type":"req","id":1,"method":"hello","params":{}}"#;
        write_raw_frame(&mut fake_stdin_tx, req_bytes).await?;

        let mut server_reader = RawFrameReader::new();
        let received = server_reader
            .next_frame(&mut sock_server)
            .await?
            .ok_or("expected frame on server socket")?;
        assert_eq!(received, req_bytes);

        // owod -> Bridge
        let resp_bytes = br#"{"type":"res","id":1,"ok":true,"result":{"protocol":"owo-ctl"}}"#;
        write_raw_frame(&mut sock_server, resp_bytes).await?;

        let mut stdout_reader = RawFrameReader::new();
        let echoed = stdout_reader
            .next_frame(&mut fake_stdout_rx)
            .await?
            .ok_or("expected frame on stdout")?;
        assert_eq!(echoed, resp_bytes);

        // Closing stdin cleanly finishes the relay with Ok(()).
        drop(fake_stdin_tx);
        relay.await??;
        Ok(())
    }

    #[tokio::test]
    async fn raw_frame_reader_rejects_oversized_and_trailing_newline_frames()
    -> Result<(), Box<dyn std::error::Error>> {
        // Oversized length header (> MAX_FRAME_BYTES)
        let (mut tx, mut rx) = duplex(64);
        let bad_len = u32::try_from(MAX_FRAME_BYTES + 1)?;
        tx.write_all(&bad_len.to_be_bytes()).await?;
        let mut reader = RawFrameReader::new();
        assert!(reader.next_frame(&mut rx).await.is_err());

        // Trailing newline rejected
        let (mut tx2, mut rx2) = duplex(64);
        let payload = b"{}\n";
        tx2.write_all(&u32::try_from(payload.len())?.to_be_bytes())
            .await?;
        tx2.write_all(payload).await?;
        let mut reader2 = RawFrameReader::new();
        assert!(reader2.next_frame(&mut rx2).await.is_err());
        Ok(())
    }
}
