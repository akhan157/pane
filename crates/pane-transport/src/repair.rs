//! Video frames on the wire: a reliable stream each, plus redundant *repair* datagrams.
//!
//! A stream alone delivers everything, but a lost packet costs an extra round trip, and later
//! frames cannot be decoded until it arrives. Repair packets are Reed-Solomon parity over the
//! frame's bytes: any `k` of its `k` pieces plus `m` repair packets are enough to rebuild it at once.
//!
//! Frames of up to three pieces (typing) always get as many repair packets as pieces, since that
//! costs next to nothing. Larger ones get a few, but only while the link is losing packets.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use bytes::{Bytes, BytesMut};
use pane_proto::{
    Datagram, MAX_CONTROL_MSG_BYTES, MAX_VIDEO_FRAME_BYTES, VideoFrameHeader, decode_body,
    encode_framed,
};
use quinn::{Connection, RecvStream};

/// Tag, stream, length, symbol size, index and count.
const REPAIR_OVERHEAD: usize = 1 + 8 + 4 + 2 + 1 + 1;
const SMALL_FRAME_PIECES: usize = 3;
const MAX_PIECES: usize = 160;
/// How long after a lost packet larger frames keep being protected.
const LOSSY_FOR: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SentFrame {
    /// Including repair packets.
    pub bytes: usize,
    pub repair_packets: usize,
}

/// Sends the video of one session.
pub struct FrameSender {
    conn: Connection,
    lost: u64,
    lossy_until: Option<Instant>,
}

impl FrameSender {
    pub fn new(conn: Connection) -> Self {
        let lost = conn.stats().path.lost_packets;
        Self {
            conn,
            lost,
            lossy_until: None,
        }
    }

    /// `may_repair` is false on routes that never lose packets, such as a TCP relay.
    pub async fn send(
        &mut self,
        header: &VideoFrameHeader,
        bitstream: Bytes,
        may_repair: bool,
    ) -> Result<SentFrame> {
        if bitstream.len() > MAX_VIDEO_FRAME_BYTES {
            return Err(anyhow!("video frame too large: {} bytes", bitstream.len()));
        }
        let now = Instant::now();
        let lost = self.conn.stats().path.lost_packets;
        if lost != std::mem::replace(&mut self.lost, lost) {
            self.lossy_until = Some(now + LOSSY_FOR);
        }
        let head = Bytes::from(encode_framed(header, MAX_CONTROL_MSG_BYTES)?);
        let total_len = head.len() + bitstream.len();

        let mut stream = self.conn.open_uni().await?;
        // Older frames first: later ones cannot be decoded without them. Input and other control
        // messages keep the default priority, above all video.
        let _ = stream.set_priority(-1 - (header.frame_id.min(i32::MAX as u64 - 1) as i32));
        let id = stream.id().index();
        let mut sent = SentFrame {
            bytes: total_len,
            repair_packets: 0,
        };
        if may_repair && let Some(max) = self.conn.max_datagram_size() {
            let lossy = self.lossy_until.is_some_and(|until| now < until);
            for datagram in repair_packets_split(id, &head, &bitstream, max, lossy) {
                let datagram = datagram.encode();
                sent.bytes += datagram.len();
                sent.repair_packets += 1;
                self.conn.send_datagram(datagram)?;
            }
        }
        let mut chunks = [head, bitstream];
        stream.write_chunks(&mut chunks).await?;
        stream.finish()?;
        Ok(sent)
    }
}

#[cfg(test)]
fn repair_packets(stream: u64, whole: &Bytes, max_datagram: usize, lossy: bool) -> Vec<Datagram> {
    repair_packets_split(stream, whole, &[], max_datagram, lossy)
}

fn repair_packets_split(
    stream: u64,
    head: &[u8],
    body: &[u8],
    max_datagram: usize,
    lossy: bool,
) -> Vec<Datagram> {
    // Pieces must have an even size.
    let symbol = max_datagram
        .saturating_sub(REPAIR_OVERHEAD)
        .min(u16::MAX as usize)
        & !1;
    if symbol < 64 {
        return Vec::new();
    }
    let total_len = head.len() + body.len();
    let pieces = total_len.div_ceil(symbol);
    let repairs = match pieces {
        ..=SMALL_FRAME_PIECES => pieces,
        // One lost packet touches two pieces, as packets and pieces do not line up.
        ..=MAX_PIECES if lossy => 2 + pieces.div_ceil(12),
        _ => return Vec::new(),
    };
    let Ok(parity) = encode_parity(head, body, symbol, pieces, repairs) else {
        return Vec::new();
    };
    parity
        .into_iter()
        .enumerate()
        .map(|(i, payload)| Datagram::Repair {
            stream,
            len: total_len as u32,
            index: i as u8,
            count: repairs as u8,
            payload: payload.into(),
        })
        .collect()
}

fn encode_parity(
    head: &[u8],
    body: &[u8],
    symbol: usize,
    pieces: usize,
    repairs: usize,
) -> Result<Vec<Vec<u8>>, reed_solomon_simd::Error> {
    reed_solomon_simd::encode(
        pieces,
        repairs,
        (0..pieces).map(|i| padded_piece(head, body, symbol, i)),
    )
}

fn padded_piece(head: &[u8], body: &[u8], symbol: usize, index: usize) -> Vec<u8> {
    let mut piece = vec![0u8; symbol];
    let start = index * symbol;
    let total = head.len() + body.len();
    let end = (start + symbol).min(total);
    let mut pos = start;
    let mut out = 0;
    if pos < head.len() {
        let take = end.min(head.len()) - pos;
        piece[..take].copy_from_slice(&head[pos..pos + take]);
        pos += take;
        out += take;
    }
    if pos < end {
        let body_start = pos - head.len();
        let take = end - pos;
        piece[out..out + take].copy_from_slice(&body[body_start..body_start + take]);
    }
    piece
}

/// A complete frame.
#[derive(Debug)]
pub struct ReceivedFrame {
    pub header: VideoFrameHeader,
    pub payload: Bytes,
    /// When its first packet arrived.
    pub first: Instant,
}

struct Partial {
    first: Instant,
    chunks: Vec<(u64, Bytes)>,
    repairs: BTreeMap<u8, Bytes>,
    /// Frame length and number of repair packets, known once one has arrived.
    layout: Option<(usize, usize)>,
    delivered: bool,
    /// Held in `chunks` and `repairs`.
    bytes: usize,
}

/// Puts frames together from whatever arrives first. Each frame is returned once.
#[derive(Default)]
pub struct FrameAssembler {
    partial: BTreeMap<u64, Partial>,
    /// Streams below this index are finished; late repair packets for them are ignored.
    finished: BTreeMap<u64, ()>,
}

const MAX_PARTIAL: usize = 128;
/// More than two of the largest frames there may be.
const MAX_PARTIAL_BYTES: usize = 48 * 1024 * 1024;

impl FrameAssembler {
    fn entry(&mut self, stream: u64, now: Instant) -> &mut Partial {
        while self.partial.len() >= MAX_PARTIAL && !self.partial.contains_key(&stream) {
            self.partial.pop_first();
        }
        self.partial.entry(stream).or_insert_with(|| Partial {
            first: now,
            chunks: Vec::new(),
            repairs: BTreeMap::new(),
            layout: None,
            delivered: false,
            bytes: 0,
        })
    }

    /// Makes room for `more` bytes of `stream` at the cost of the oldest others.
    fn make_room(&mut self, stream: u64, more: usize) {
        let mut held: usize = self.partial.values().map(|p| p.bytes).sum();
        while held + more > MAX_PARTIAL_BYTES {
            let Some(oldest) = self.partial.keys().copied().find(|s| *s != stream) else {
                return;
            };
            held -= self.partial.remove(&oldest).map_or(0, |p| p.bytes);
        }
    }

    pub fn on_chunk(
        &mut self,
        stream: u64,
        offset: u64,
        data: Bytes,
        now: Instant,
    ) -> Option<ReceivedFrame> {
        self.make_room(stream, data.len());
        let partial = self.entry(stream, now);
        if partial.delivered {
            return None;
        }
        partial.bytes += data.len();
        partial.chunks.push((offset, data));
        partial.try_repair()
    }

    /// The stream has delivered all of its bytes.
    pub fn on_stream_end(&mut self, stream: u64) -> Option<ReceivedFrame> {
        self.finished.insert(stream, ());
        while self.finished.len() > MAX_PARTIAL {
            self.finished.pop_first();
        }
        let mut partial = self.partial.remove(&stream)?;
        if partial.delivered {
            return None;
        }
        if partial.chunks.len() == 1 && partial.chunks[0].0 == 0 {
            let (_, only) = partial.chunks.pop().unwrap();
            return partial.finish(only);
        }
        partial.chunks.sort_by_key(|(offset, _)| *offset);
        let total: usize = partial.chunks.iter().map(|(_, d)| d.len()).sum();
        let mut whole = BytesMut::with_capacity(total);
        for (offset, data) in &partial.chunks {
            if *offset != whole.len() as u64 {
                return None;
            }
            whole.extend_from_slice(data);
        }
        partial.finish(whole.freeze())
    }

    /// The stream was reset or the frame is no longer wanted.
    pub fn forget(&mut self, stream: u64) {
        self.partial.remove(&stream);
    }

    pub fn on_repair(
        &mut self,
        stream: u64,
        len: u32,
        index: u8,
        count: u8,
        payload: Bytes,
        now: Instant,
    ) -> Option<ReceivedFrame> {
        let len = len as usize;
        let symbol = payload.len();
        if self.finished.contains_key(&stream)
            || len == 0
            || len > MAX_VIDEO_FRAME_BYTES + MAX_CONTROL_MSG_BYTES + 4
            || symbol < 64
            || !symbol.is_multiple_of(2)
            || index >= count
            || len.div_ceil(symbol) > MAX_PIECES
        {
            return None;
        }
        self.make_room(stream, symbol);
        let partial = self.entry(stream, now);
        if partial.delivered {
            return None;
        }
        let consistent = partial.layout.is_none_or(|l| l == (len, count as usize))
            && partial.repairs.values().all(|r| r.len() == symbol);
        if !consistent {
            return None;
        }
        partial.layout = Some((len, count as usize));
        if partial.repairs.insert(index, payload).is_none() {
            partial.bytes += symbol;
        }
        partial.try_repair()
    }
}

impl Partial {
    fn try_repair(&mut self) -> Option<ReceivedFrame> {
        let (len, repairs) = self.layout?;
        let symbol = self.repairs.values().next()?.len();
        let pieces = len.div_ceil(symbol);
        // Cheap check first: enough bytes in total?
        let have: usize = self.chunks.iter().map(|(_, d)| d.len()).sum();
        if have + self.repairs.len() * symbol < len {
            return None;
        }
        self.chunks.sort_by_key(|(offset, _)| *offset);
        // Contiguous byte ranges received so far; check recoverability before allocating.
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        for (offset, data) in &self.chunks {
            let start = *offset as usize;
            let end = start.checked_add(data.len()).filter(|end| *end <= len)?;
            match ranges.last_mut() {
                Some((_, last)) if *last >= start => *last = end.max(*last),
                _ => ranges.push((start, end)),
            }
        }
        let complete = |i: usize| {
            let (start, end) = (i * symbol, ((i + 1) * symbol).min(len));
            ranges.iter().any(|(a, b)| *a <= start && end <= *b)
        };
        let missing: Vec<usize> = (0..pieces).filter(|i| !complete(*i)).collect();
        if missing.len() > self.repairs.len() {
            return None;
        }
        let mut whole = vec![0u8; pieces * symbol];
        for (offset, data) in &self.chunks {
            let start = *offset as usize;
            whole[start..start + data.len()].copy_from_slice(data);
        }
        if !missing.is_empty() {
            let present = (0..pieces)
                .filter(|i| missing.binary_search(i).is_err())
                .map(|i| (i, &whole[i * symbol..(i + 1) * symbol]));
            let restored = reed_solomon_simd::decode(
                pieces,
                repairs,
                present,
                self.repairs.iter().map(|(i, d)| (*i as usize, d)),
            )
            .ok()?;
            for (i, piece) in restored {
                whole[i * symbol..(i + 1) * symbol].copy_from_slice(&piece);
            }
        }
        whole.truncate(len);
        self.finish(whole.into())
    }

    /// Splits `[u32 BE header length][header][bitstream]`.
    fn finish(&mut self, data: Bytes) -> Option<ReceivedFrame> {
        let header_len = u32::from_be_bytes(data.get(..4)?.try_into().ok()?) as usize;
        if header_len > MAX_CONTROL_MSG_BYTES {
            return None;
        }
        let header: VideoFrameHeader = decode_body(data.get(4..4 + header_len)?).ok()?;
        if data.len() != 4 + header_len + header.payload_len as usize {
            return None;
        }
        self.delivered = true;
        self.chunks.clear();
        self.repairs.clear();
        self.bytes = 0;
        Some(ReceivedFrame {
            header,
            payload: data.slice(4 + header_len..),
            first: self.first,
        })
    }
}

/// Feeds one frame's stream into the assembler. `deliver` is called at most once.
pub async fn receive_stream(
    mut stream: RecvStream,
    assembler: &std::sync::Mutex<FrameAssembler>,
    deliver: impl Fn(ReceivedFrame),
) -> Result<()> {
    let id = stream.id().index();
    let lock = || assembler.lock().unwrap_or_else(|e| e.into_inner());
    let mut total = 0;
    loop {
        let chunk = match stream.read_chunk(usize::MAX, false).await {
            Ok(chunk) => chunk,
            Err(err) => {
                lock().forget(id);
                return Err(err.into());
            }
        };
        let frame = match chunk {
            Some(chunk) => {
                total += chunk.bytes.len();
                if total > MAX_VIDEO_FRAME_BYTES + MAX_CONTROL_MSG_BYTES + 4 {
                    lock().forget(id);
                    return Err(anyhow!("video frame too large"));
                }
                lock().on_chunk(id, chunk.offset, chunk.bytes, Instant::now())
            }
            None => {
                let frame = lock().on_stream_end(id);
                if let Some(frame) = frame {
                    deliver(frame);
                }
                return Ok(());
            }
        };
        if let Some(frame) = frame {
            deliver(frame);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pane_proto::FrameKind;

    fn frame(payload: usize) -> (VideoFrameHeader, Bytes) {
        let header = VideoFrameHeader {
            session_epoch: 1,
            frame_id: 9,
            reference_frame_id: 8,
            kind: FrameKind::Delta,
            last_input_seq: 0,
            capture_us: 1,
            encode_done_us: 2,
            payload_len: payload as u32,
            damage: vec![],
        };
        let mut all = encode_framed(&header, MAX_CONTROL_MSG_BYTES).unwrap();
        all.extend((0..payload).map(|i| (i * 31 % 251) as u8));
        (header, all.into())
    }

    fn feed(a: &mut FrameAssembler, d: Datagram) -> Option<ReceivedFrame> {
        let Datagram::Repair {
            stream,
            len,
            index,
            count,
            payload,
        } = d
        else {
            panic!()
        };
        a.on_repair(stream, len, index, count, payload, Instant::now())
    }

    #[test]
    fn unfinished_frames_do_not_fill_the_memory() {
        let mut a = FrameAssembler::default();
        let piece = Bytes::from(vec![0; 1024 * 1024]);
        for stream in 0..100 {
            for i in 0..4 {
                a.on_chunk(
                    stream,
                    i * piece.len() as u64,
                    piece.clone(),
                    Instant::now(),
                );
            }
            let held: usize = a
                .partial
                .values()
                .flat_map(|p| &p.chunks)
                .map(|c| c.1.len())
                .sum();
            assert!(held <= MAX_PARTIAL_BYTES);
        }
        // Finished ones do not count, however many there are.
        let (_, all) = frame(3 * 1024 * 1024);
        a.on_chunk(200, 0, all.slice(..1000), Instant::now());
        for stream in 201..260 {
            a.on_chunk(stream, 0, all.clone(), Instant::now());
            assert!(a.on_stream_end(stream).is_some());
        }
        a.on_chunk(200, 1000, all.slice(1000..), Instant::now());
        assert!(a.on_stream_end(200).is_some());
    }

    #[test]
    fn typing_survives_without_its_stream_and_is_delivered_once() {
        for size in [5, 900, 3000] {
            let (header, all) = frame(size);
            let packets = repair_packets(4, &all, 1200, false);
            assert_eq!(packets.len(), all.len().div_ceil(1182));
            let mut a = FrameAssembler::default();
            let got: Vec<_> = packets
                .into_iter()
                .filter_map(|p| feed(&mut a, p))
                .collect();
            assert_eq!(got.len(), 1);
            assert_eq!(got[0].header, header);
            assert_eq!(got[0].payload, all.slice(all.len() - size..));
            // The stream's copy arrives later.
            assert!(a.on_chunk(4, 0, all.clone(), Instant::now()).is_none());
            assert!(a.on_stream_end(4).is_none());
            assert!(a.partial.is_empty());
            for p in repair_packets(4, &all, 1200, false) {
                assert!(feed(&mut a, p).is_none(), "late repair packets are ignored");
            }
        }
    }

    #[test]
    fn large_frames_recover_lost_packets_only_on_lossy_links() {
        let (_, all) = frame(40_000);
        assert!(repair_packets(1, &all, 1200, false).is_empty());
        let packets = repair_packets(1, &all, 1200, true);
        assert!((4..8).contains(&packets.len()), "{}", packets.len());

        // Two of the stream's packets, which are larger than repair packets, never arrive.
        let mut a = FrameAssembler::default();
        let mut got = None;
        for (i, start) in (0..all.len()).step_by(1400).enumerate() {
            if i != 3 && i != 17 {
                let chunk = all.slice(start..(start + 1400).min(all.len()));
                got = got.or(a.on_chunk(1, start as u64, chunk, Instant::now()));
            }
        }
        assert!(got.is_none());
        for p in packets {
            got = got.or(feed(&mut a, p));
        }
        assert_eq!(got.unwrap().payload, all.slice(all.len() - 40_000..));
    }

    #[test]
    fn stream_alone_is_enough_in_any_order() {
        let (_, all) = frame(5_000);
        let mut a = FrameAssembler::default();
        assert!(
            a.on_chunk(2, 3000, all.slice(3000..), Instant::now())
                .is_none()
        );
        assert!(
            a.on_chunk(2, 0, all.slice(..3000), Instant::now())
                .is_none()
        );
        assert_eq!(a.on_stream_end(2).unwrap().payload.len(), 5_000);
    }

    #[test]
    fn nonsense_is_rejected_and_memory_stays_bounded() {
        let mut a = FrameAssembler::default();
        let now = Instant::now();
        let junk = Bytes::from(vec![7u8; 200]);
        assert!(a.on_repair(1, 100, 0, 0, junk.clone(), now).is_none());
        assert!(a.on_repair(1, 0, 0, 1, junk.clone(), now).is_none());
        assert!(a.on_repair(1, u32::MAX, 0, 1, junk.clone(), now).is_none());
        assert!(
            a.on_repair(1, 100, 0, 1, Bytes::from(vec![1u8; 63]), now)
                .is_none()
        );
        assert!(
            a.on_repair(1, 100, 0, 1, junk.clone(), now).is_none(),
            "no valid header"
        );
        assert!(a.on_chunk(1, u64::MAX, junk.clone(), now).is_none());
        for s in 0..10_000 {
            a.on_chunk(s, 0, junk.clone(), now);
            a.on_stream_end(s + 20_000);
        }
        assert!(a.partial.len() <= MAX_PARTIAL && a.finished.len() <= MAX_PARTIAL);
    }

    /// Frames arrive in pieces, twice, in any order, partly not at all, and mixed with lies.
    #[test]
    fn whatever_arrives_only_whole_frames_come_out() {
        let mut seed = 0xf00d_u64;
        let mut below = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let now = Instant::now();
        let (mut whole, mut lied_to) = (0, 0);
        for round in 0..600 {
            let (_, all) = frame([5, 700, 3_000, 20_000][below(4)]);
            let liar = round % 3 == 0;
            let mut a = FrameAssembler::default();
            let mut events: Vec<Option<(u64, Bytes)>> = Vec::new();
            for start in (0..all.len()).step_by(1300) {
                let piece = (
                    start as u64,
                    all.slice(start..(start + 1300).min(all.len())),
                );
                for _ in 0..[0, 1, 1, 1, 1, 2][below(6)] {
                    events.push(Some(piece.clone()));
                }
            }
            let mut packets = repair_packets(1, &all, 1200, true);
            packets.retain(|_| below(5) > 0);
            events.extend(packets.iter().map(|_| None));
            for i in (1..events.len()).rev() {
                events.swap(i, below(i + 1));
            }
            let mut sent = 0;
            let mut out = Vec::new();
            for event in events {
                if liar {
                    let junk = Bytes::from(vec![below(256) as u8; 64 + 2 * below(600)]);
                    sent += junk.len();
                    let len = [1, all.len(), 100_000, 15 << 20, usize::MAX][below(5)] as u32;
                    let (index, count) = (below(256) as u8, below(256) as u8);
                    out.extend(match below(3) {
                        0 => a.on_chunk(1, below(30_000) as u64, junk, now),
                        1 => a.on_repair(1, len, index, count, junk, now),
                        _ => a.on_repair(below(300) as u64, len, index, count, junk, now),
                    });
                }
                out.extend(match event {
                    Some((offset, piece)) => {
                        sent += piece.len();
                        a.on_chunk(1, offset, piece, now)
                    }
                    None => {
                        let packet = packets.pop().unwrap();
                        sent += packet.encode().len();
                        feed(&mut a, packet)
                    }
                });
                // Only what has really arrived takes up memory.
                let held = a.partial.values().map(|p| {
                    p.chunks.iter().map(|c| c.1.len()).sum::<usize>()
                        + p.repairs.values().map(Bytes::len).sum::<usize>()
                });
                assert!(held.sum::<usize>() <= sent);
            }
            out.extend(a.on_stream_end(1));
            if liar {
                lied_to += 1;
                continue;
            }
            assert!(out.len() <= 1, "delivered twice");
            for got in out {
                assert_eq!(got.payload, all.slice(all.len() - got.payload.len()..));
                whole += 1;
            }
        }
        assert!(whole > 200 && lied_to == 200, "{whole} {lied_to}");
    }
}
