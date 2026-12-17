use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::ingest::bencode::{self, BValue};

const BT_PSTR: &[u8] = b"BitTorrent protocol";
const MSG_EXTENDED: u8 = 20;
const EXT_HANDSHAKE_ID: u8 = 0;
const OUR_UT_METADATA_ID: u8 = 1;

const METADATA_PIECE_SIZE: usize = 16 * 1024;
const MAX_METADATA_BYTES: usize = 16 * 1024 * 1024; // 16 MiB safety cap
const MAX_WIRE_MESSAGE_BYTES: usize = 256 * 1024; // 256 KiB per wire frame cap
const PIPELINE_DEPTH: usize = 8;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(6);
const TOTAL_PEER_TIMEOUT: Duration = Duration::from_secs(20);

/// Connect to a single BitTorrent peer, perform BEP 10 + BEP 9 (`ut_metadata`) metadata-only
/// exchange, cryptographically verify `SHA-1(info_bytes) == info_hash`, and return the raw
/// bencoded `info` dictionary bytes. Never requests or transfers any torrent payload pieces.
pub async fn fetch_info_dict_from_peer(
    peer: SocketAddr,
    info_hash: [u8; 20],
    peer_id: [u8; 20],
) -> Result<Vec<u8>> {
    timeout(TOTAL_PEER_TIMEOUT, fetch_inner(peer, info_hash, peer_id))
        .await
        .context("BEP 9 peer session timed out")?
}

async fn fetch_inner(peer: SocketAddr, info_hash: [u8; 20], peer_id: [u8; 20]) -> Result<Vec<u8>> {
    let mut stream = timeout(CONNECT_TIMEOUT, TcpStream::connect(peer))
        .await
        .context("TCP connect timeout")?
        .context("TCP connect failed")?;
    let _ = stream.set_nodelay(true);

    // 1. Send 68-byte BitTorrent handshake with BEP 10 extension bit (reserved[5] |= 0x10).
    let mut hs = [0u8; 68];
    hs[0] = 19;
    hs[1..20].copy_from_slice(BT_PSTR);
    hs[25] = 0x10; // BEP 10 extension protocol
    hs[28..48].copy_from_slice(&info_hash);
    hs[48..68].copy_from_slice(&peer_id);

    timeout(IO_TIMEOUT, stream.write_all(&hs))
        .await
        .context("handshake write timeout")??;

    // 2. Read peer's 68-byte handshake and verify infohash + BEP 10 support.
    let mut peer_hs = [0u8; 68];
    timeout(IO_TIMEOUT, stream.read_exact(&mut peer_hs))
        .await
        .context("handshake read timeout")??;
    if peer_hs[0] != 19 || &peer_hs[1..20] != BT_PSTR {
        bail!("peer sent invalid BitTorrent protocol header");
    }
    if peer_hs[28..48] != info_hash {
        bail!("peer returned mismatched infohash");
    }
    if (peer_hs[25] & 0x10) == 0 {
        bail!("peer does not advertise BEP 10 extension support");
    }

    // 3. Send our BEP 10 extended handshake advertising `ut_metadata` = 1.
    send_extended_message(&mut stream, EXT_HANDSHAKE_ID, b"d1:md11:ut_metadatai1eee").await?;

    // 4. Process wire frames until we assemble all verified metadata pieces.
    let mut peer_ut_metadata_id: Option<u8> = None;
    let mut metadata_size: usize = 0;
    let mut pieces: Vec<Option<Vec<u8>>> = Vec::new();
    let mut next_to_request: usize = 0;
    let mut received_count: usize = 0;

    loop {
        let mut len_buf = [0u8; 4];
        timeout(IO_TIMEOUT, stream.read_exact(&mut len_buf))
            .await
            .context("message length read timeout")??;
        let msg_len = u32::from_be_bytes(len_buf) as usize;
        if msg_len == 0 {
            continue; // keep-alive
        }
        if msg_len > MAX_WIRE_MESSAGE_BYTES {
            bail!("peer sent oversized wire frame ({msg_len} bytes)");
        }

        let mut frame = vec![0u8; msg_len];
        timeout(IO_TIMEOUT, stream.read_exact(&mut frame))
            .await
            .context("message body read timeout")??;

        if frame[0] != MSG_EXTENDED || frame.len() < 2 {
            continue; // ignore choke/unchoke/have/bitfield/etc.
        }
        let ext_id = frame[1];
        let payload = &frame[2..];

        if ext_id == EXT_HANDSHAKE_ID {
            let val = bencode::decode(payload).context("decoding peer BEP 10 handshake")?;
            let dict = val
                .as_dict()
                .ok_or_else(|| anyhow::anyhow!("peer BEP 10 handshake is not a dict"))?;

            let ut_id = dict
                .get(b"m".as_slice())
                .and_then(BValue::as_dict)
                .and_then(|m| m.get(b"ut_metadata".as_slice()))
                .and_then(BValue::as_int)
                .and_then(|v| u8::try_from(v).ok())
                .filter(|&v| v > 0)
                .ok_or_else(|| anyhow::anyhow!("peer does not support ut_metadata"))?;

            let meta_sz = dict
                .get(b"metadata_size".as_slice())
                .and_then(BValue::as_int)
                .and_then(|v| usize::try_from(v).ok())
                .filter(|&v| v > 0 && v <= MAX_METADATA_BYTES)
                .ok_or_else(|| anyhow::anyhow!("peer missing or invalid metadata_size"))?;

            peer_ut_metadata_id = Some(ut_id);
            metadata_size = meta_sz;
            let num_pieces = meta_sz.div_ceil(METADATA_PIECE_SIZE);
            pieces = vec![None; num_pieces];
            next_to_request = 0;

            request_pipeline(
                &mut stream,
                ut_id,
                &mut next_to_request,
                num_pieces,
                PIPELINE_DEPTH,
            )
            .await?;
        } else if ext_id == OUR_UT_METADATA_ID {
            let Some(peer_ext_id) = peer_ut_metadata_id else {
                continue;
            };
            let (hdr_val, hdr_len) =
                bencode::decode_prefix(payload).context("decoding BEP 9 header dict")?;
            let hdr = hdr_val
                .as_dict()
                .ok_or_else(|| anyhow::anyhow!("BEP 9 header is not a dict"))?;
            let msg_type = hdr
                .get(b"msg_type".as_slice())
                .and_then(BValue::as_int)
                .ok_or_else(|| anyhow::anyhow!("BEP 9 header missing msg_type"))?;
            let piece_idx = hdr
                .get(b"piece".as_slice())
                .and_then(BValue::as_int)
                .and_then(|v| usize::try_from(v).ok())
                .ok_or_else(|| anyhow::anyhow!("BEP 9 header missing valid piece index"))?;

            if msg_type == 2 {
                bail!("peer rejected ut_metadata piece {piece_idx}");
            }
            if msg_type != 1 {
                continue; // ignore peer requests
            }
            if piece_idx >= pieces.len() {
                bail!("peer sent out-of-range metadata piece {piece_idx}");
            }

            let expected_len = expected_piece_len(metadata_size, piece_idx, pieces.len());
            let piece_data = &payload[hdr_len..];
            if piece_data.len() != expected_len {
                bail!(
                    "metadata piece {piece_idx} length mismatch: got {}, expected {expected_len}",
                    piece_data.len()
                );
            }

            if pieces[piece_idx].is_none() {
                pieces[piece_idx] = Some(piece_data.to_vec());
                received_count += 1;
            }

            if received_count == pieces.len() {
                let mut assembled = Vec::with_capacity(metadata_size);
                for chunk in pieces.into_iter().flatten() {
                    assembled.extend_from_slice(&chunk);
                }
                if assembled.len() != metadata_size {
                    bail!("assembled metadata size mismatch");
                }

                // Cryptographic BEP 3 verification: SHA-1(info) MUST equal target infohash.
                let mut hasher = Sha1::new();
                hasher.update(&assembled);
                let digest: [u8; 20] = hasher.finalize().into();
                if digest != info_hash {
                    bail!(
                        "BEP 9 SHA-1 verification failed: got {}, expected {}",
                        hex::encode(digest),
                        hex::encode(info_hash)
                    );
                }

                // Verify info dictionary is valid bencode before returning.
                let (parsed, consumed) = bencode::decode_prefix(&assembled)
                    .context("validating assembled BEP 9 info dict")?;
                if consumed != assembled.len() || parsed.as_dict().is_none() {
                    bail!("assembled BEP 9 payload is not a valid bencoded info dictionary");
                }

                let _ = stream.shutdown().await;
                return Ok(assembled);
            }

            // Keep request pipeline topped up.
            if next_to_request < pieces.len() {
                request_pipeline(
                    &mut stream,
                    peer_ext_id,
                    &mut next_to_request,
                    pieces.len(),
                    1,
                )
                .await?;
            }
        }
    }
}

fn expected_piece_len(total_size: usize, piece_idx: usize, num_pieces: usize) -> usize {
    if piece_idx + 1 == num_pieces {
        let rem = total_size % METADATA_PIECE_SIZE;
        if rem == 0 { METADATA_PIECE_SIZE } else { rem }
    } else {
        METADATA_PIECE_SIZE
    }
}

async fn request_pipeline(
    stream: &mut TcpStream,
    peer_ext_id: u8,
    next_idx: &mut usize,
    total_pieces: usize,
    count: usize,
) -> Result<()> {
    for _ in 0..count {
        if *next_idx >= total_pieces {
            break;
        }
        let req = format!("d8:msg_typei0e5:piecei{}ee", *next_idx);
        send_extended_message(stream, peer_ext_id, req.as_bytes()).await?;
        *next_idx += 1;
    }
    Ok(())
}

async fn send_extended_message(stream: &mut TcpStream, ext_id: u8, payload: &[u8]) -> Result<()> {
    let total_len = u32::try_from(2 + payload.len()).context("extended message too large")?;
    let mut frame = Vec::with_capacity(6 + payload.len());
    frame.extend_from_slice(&total_len.to_be_bytes());
    frame.push(MSG_EXTENDED);
    frame.push(ext_id);
    frame.extend_from_slice(payload);
    timeout(IO_TIMEOUT, stream.write_all(&frame))
        .await
        .context("extended message write timeout")??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    async fn spawn_mock_bep9_peer(info_bytes: Vec<u8>, corrupt_payload: bool) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();

            // Read client handshake
            let mut client_hs = [0u8; 68];
            sock.read_exact(&mut client_hs).await.unwrap();

            // Reply with BEP 10 handshake echoing infohash
            let mut server_hs = [0u8; 68];
            server_hs[0] = 19;
            server_hs[1..20].copy_from_slice(BT_PSTR);
            server_hs[25] = 0x10;
            server_hs[28..48].copy_from_slice(&client_hs[28..48]);
            server_hs[48..68].copy_from_slice(b"-MK0001-012345678901");
            sock.write_all(&server_hs).await.unwrap();

            // Read client BEP 10 extended handshake
            let mut len_buf = [0u8; 4];
            sock.read_exact(&mut len_buf).await.unwrap();
            let len = u32::from_be_bytes(len_buf) as usize;
            let mut frame = vec![0u8; len];
            sock.read_exact(&mut frame).await.unwrap();
            assert_eq!(frame[0], MSG_EXTENDED);
            assert_eq!(frame[1], EXT_HANDSHAKE_ID);

            // Send server BEP 10 handshake with ut_metadata=7 and metadata_size
            let ext_hs = format!(
                "d1:md11:ut_metadatai7ee13:metadata_sizei{}ee",
                info_bytes.len()
            );
            send_extended_message(&mut sock, EXT_HANDSHAKE_ID, ext_hs.as_bytes())
                .await
                .unwrap();

            // Serve piece requests
            let num_pieces = info_bytes.len().div_ceil(METADATA_PIECE_SIZE);
            for _ in 0..num_pieces {
                let mut lbuf = [0u8; 4];
                if sock.read_exact(&mut lbuf).await.is_err() {
                    break;
                }
                let l = u32::from_be_bytes(lbuf) as usize;
                let mut f = vec![0u8; l];
                sock.read_exact(&mut f).await.unwrap();
                assert_eq!(f[0], MSG_EXTENDED);
                assert_eq!(f[1], 7);

                let req = bencode::decode(&f[2..]).unwrap();
                let piece_idx = req
                    .as_dict()
                    .unwrap()
                    .get(b"piece".as_slice())
                    .unwrap()
                    .as_int()
                    .unwrap() as usize;

                let start = piece_idx * METADATA_PIECE_SIZE;
                let end = (start + METADATA_PIECE_SIZE).min(info_bytes.len());
                let mut chunk = info_bytes[start..end].to_vec();
                if corrupt_payload && !chunk.is_empty() {
                    chunk[0] ^= 0xFF;
                }

                let mut payload = format!(
                    "d8:msg_typei1e5:piecei{piece_idx}e10:total_sizei{}ee",
                    info_bytes.len()
                )
                .into_bytes();
                payload.extend_from_slice(&chunk);
                send_extended_message(&mut sock, OUR_UT_METADATA_ID, &payload)
                    .await
                    .unwrap();
            }
        });

        addr
    }

    #[tokio::test]
    async fn fetches_and_verifies_multi_piece_metadata() {
        // Build a valid info dict > 16 KiB so multi-piece pipelining is exercised.
        let fake_pieces = vec![b'A'; 20_000];
        let mut info = Vec::new();
        info.extend_from_slice(
            b"d6:lengthi1048576e4:name12:big_book.pdf12:piece lengthi16384e6:pieces20000:",
        );
        info.extend_from_slice(&fake_pieces);
        info.push(b'e');

        let mut hasher = Sha1::new();
        hasher.update(&info);
        let hash: [u8; 20] = hasher.finalize().into();

        let peer = spawn_mock_bep9_peer(info.clone(), false).await;
        let fetched = fetch_info_dict_from_peer(peer, hash, *b"-AM0200-012345678901")
            .await
            .unwrap();
        assert_eq!(fetched, info);
    }

    #[tokio::test]
    async fn rejects_corrupted_bep9_metadata() {
        let info = b"d6:lengthi4096e4:name8:test.bin12:piece lengthi16384e6:pieces20:01234567890123456789e".to_vec();
        let mut hasher = Sha1::new();
        hasher.update(&info);
        let hash: [u8; 20] = hasher.finalize().into();

        let peer = spawn_mock_bep9_peer(info, true).await;
        let err = fetch_info_dict_from_peer(peer, hash, *b"-AM0200-012345678901")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("SHA-1 verification failed"));
    }
}
