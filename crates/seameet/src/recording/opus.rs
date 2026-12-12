use std::io::{self, Cursor};
use std::mem::take;

use bytes::Bytes;
use ogg::{PacketReader, PacketWriteEndInfo, PacketWriter};

use crate::domain::ParticipantId;

pub(crate) const SAMPLES_PER_MS: u64 = 48;
pub(crate) const FRAME_SAMPLES: u64 = 960;
pub(crate) const SILENCE_FRAME: [u8; 3] = [0xF8, 0xFF, 0xFE];
pub(crate) const OPUS_HEAD: [u8; 19] = [
    b'O', b'p', b'u', b's', b'H', b'e', b'a', b'd', 1, 1, 0, 0, 0x80, 0xBB, 0, 0, 0, 0, 0,
];
pub(crate) const OPUS_TAGS: [u8; 23] = [
    b'O', b'p', b'u', b's', b'T', b'a', b'g', b's', 7, 0, 0, 0, b's', b'e', b'a', b'm', b'e', b'e',
    b't', 0, 0, 0, 0,
];
pub(crate) const PACKETS_PER_PAGE: usize = 50;

const MAX_PACKET_SAMPLES: u32 = 5760;
/// Largest RTP payload on an Ethernet path; a single Opus frame is at most
/// 1275 bytes.
pub(crate) const MAX_PACKET_BYTES: usize = 1500;

pub(crate) fn packet_samples(packet: &[u8]) -> Option<u32> {
    if packet.len() > MAX_PACKET_BYTES {
        return None;
    }
    let toc = *packet.first()?;
    let config = usize::from(toc >> 3);
    let frame: u32 = match config {
        0..=11 => [480, 960, 1920, 2880][config & 3],
        12..=15 => [480, 960][config & 1],
        _ => [120, 240, 480, 960][config & 3],
    };
    let count = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => match u32::from(*packet.get(1)? & 0x3F) {
            0 => return None,
            m => m,
        },
    };
    let total = frame * count;
    (total <= MAX_PACKET_SAMPLES).then_some(total)
}

pub(crate) fn stream_serial(pid: ParticipantId) -> u32 {
    let b = pid.as_uuid().as_bytes();
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

pub(crate) struct OggOpusWriter {
    writer: PacketWriter<'static, Vec<u8>>,
    serial: u32,
    granule: u64,
    payload_bytes: usize,
    pending: Option<Vec<u8>>,
    in_page: usize,
}

impl OggOpusWriter {
    pub(crate) fn new(serial: u32) -> Self {
        let mut writer = PacketWriter::new(Vec::new());
        let head = writer.write_packet(OPUS_HEAD.to_vec(), serial, PacketWriteEndInfo::EndPage, 0);
        let tags = writer.write_packet(OPUS_TAGS.to_vec(), serial, PacketWriteEndInfo::EndPage, 0);
        debug_assert!(head.is_ok() && tags.is_ok());
        Self {
            writer,
            serial,
            granule: 0,
            payload_bytes: 0,
            pending: None,
            in_page: 0,
        }
    }

    pub(crate) fn push(&mut self, packet: &[u8], samples: u32) -> io::Result<()> {
        self.flush_pending(false)?;
        self.pending = Some(packet.to_vec());
        self.granule += u64::from(samples);
        self.payload_bytes += packet.len();
        Ok(())
    }

    pub(crate) fn push_silence(&mut self, frames: u64) -> io::Result<()> {
        for _ in 0..frames {
            self.push(&SILENCE_FRAME, FRAME_SAMPLES as u32)?;
        }
        Ok(())
    }

    pub(crate) fn granule(&self) -> u64 {
        self.granule
    }

    pub(crate) fn payload_bytes(&self) -> usize {
        self.payload_bytes
    }

    pub(crate) fn take_bytes(&mut self) -> Vec<u8> {
        take(self.writer.inner_mut())
    }

    pub(crate) fn finish(mut self) -> io::Result<Vec<u8>> {
        if self.pending.is_none() {
            self.push(&SILENCE_FRAME, FRAME_SAMPLES as u32)?;
        }
        self.flush_pending(true)?;
        Ok(self.writer.into_inner())
    }

    fn flush_pending(&mut self, end_stream: bool) -> io::Result<()> {
        let Some(packet) = self.pending.take() else {
            return Ok(());
        };
        self.in_page += 1;
        let info = if end_stream {
            PacketWriteEndInfo::EndStream
        } else if self.in_page >= PACKETS_PER_PAGE {
            self.in_page = 0;
            PacketWriteEndInfo::EndPage
        } else {
            PacketWriteEndInfo::NormalPacket
        };
        self.writer
            .write_packet(packet, self.serial, info, self.granule)
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum OggOpusError {
    #[error("not an Ogg/Opus stream")]
    NotOpus,
    #[error(transparent)]
    Ogg(#[from] ogg::OggReadError),
}

pub(crate) fn read_audio_packets(bytes: Bytes) -> Result<Vec<Vec<u8>>, OggOpusError> {
    let mut reader = PacketReader::new(Cursor::new(bytes));
    let head = reader.read_packet()?.ok_or(OggOpusError::NotOpus)?;
    if !head.data.starts_with(b"OpusHead") {
        return Err(OggOpusError::NotOpus);
    }
    let tags = reader.read_packet()?.ok_or(OggOpusError::NotOpus)?;
    if !tags.data.starts_with(b"OpusTags") {
        return Err(OggOpusError::NotOpus);
    }
    let mut out = Vec::new();
    while let Some(packet) = reader.read_packet()? {
        out.push(packet.data);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn ogg_crc(bytes: &[u8]) -> u32 {
        let mut crc = 0u32;
        for &b in bytes {
            crc ^= u32::from(b) << 24;
            for _ in 0..8 {
                crc = if crc & 0x8000_0000 != 0 {
                    (crc << 1) ^ 0x04C1_1DB7
                } else {
                    crc << 1
                };
            }
        }
        crc
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn read_all(bytes: Vec<u8>) -> Vec<ogg::Packet> {
        let mut reader = ogg::PacketReader::new(Cursor::new(bytes));
        let mut out = Vec::new();
        while let Some(p) = reader.read_packet().unwrap() {
            out.push(p);
        }
        out
    }

    #[test]
    fn ogg_crc_check_value() {
        assert_eq!(ogg_crc(b"123456789"), 0x89A1_897F);
    }

    #[test]
    fn opus_head_and_tags_layout() {
        assert_eq!(
            OPUS_HEAD.to_vec(),
            hex("4f707573486561640101000080bb0000000000")
        );
        assert_eq!(
            OPUS_TAGS.to_vec(),
            hex("4f70757354616773070000007365616d65657400000000")
        );
    }

    #[test]
    fn first_page_is_a_valid_opus_head_page() {
        let bytes = OggOpusWriter::new(0x0102_0304).take_bytes();
        assert_eq!(&bytes[0..4], b"OggS");
        assert_eq!(bytes[4], 0);
        assert_eq!(bytes[5], 0x02);
        assert_eq!(bytes[6..14], [0; 8]);
        assert_eq!(bytes[14..18], 0x0102_0304u32.to_le_bytes());
        assert_eq!(bytes[18..22], [0; 4]);
        assert_eq!(bytes[26], 1);
        assert_eq!(bytes[27], 19);
        assert_eq!(bytes[28..47], OPUS_HEAD);
        let stored = u32::from_le_bytes(bytes[22..26].try_into().unwrap());
        let mut page = bytes[..47].to_vec();
        page[22..26].copy_from_slice(&[0; 4]);
        assert_eq!(stored, ogg_crc(&page));
    }

    #[test]
    fn packet_samples_follow_rfc6716() {
        assert_eq!(packet_samples(&[0xF8, 0xFF, 0xFE]), Some(960));
        assert_eq!(packet_samples(&[0x78]), Some(960));
        assert_eq!(packet_samples(&[0x08]), Some(960));
        assert_eq!(packet_samples(&[0x01]), Some(960));
        assert_eq!(packet_samples(&[0x0B, 0x03]), Some(2880));
        assert_eq!(packet_samples(&[0xE0]), Some(120));
        assert_eq!(packet_samples(&[]), None);
        assert_eq!(packet_samples(&[0x03, 0x00]), None);
        assert_eq!(packet_samples(&[0x0B]), None);
        assert_eq!(packet_samples(&[0x03, 0x3F]), None);
    }

    #[test]
    fn oversized_packet_has_no_duration() {
        assert_eq!(packet_samples(&[0x78; MAX_PACKET_BYTES]), Some(960));
        assert_eq!(packet_samples(&[0x78; MAX_PACKET_BYTES + 1]), None);
    }

    #[test]
    fn granule_counts_samples_and_last_page_is_eos() {
        let mut w = OggOpusWriter::new(7);
        for i in 0..120u8 {
            w.push(&[0x78, i], 960).unwrap();
        }
        let packets = read_all(w.finish().unwrap());
        assert_eq!(packets.len(), 122);
        assert!(packets.iter().all(|p| p.stream_serial() == 7));
        assert_eq!(packets[51].absgp_page(), 48_000);
        let last = packets.last().unwrap();
        assert_eq!(last.absgp_page(), 115_200);
        assert!(last.last_in_stream());
    }

    #[test]
    fn round_trip_audio_packets() {
        let mut w = OggOpusWriter::new(1);
        w.push(&[0x78, 1], 960).unwrap();
        w.push_silence(2).unwrap();
        w.push(&[0x78, 2], 960).unwrap();
        assert_eq!(w.granule(), 4 * 960);
        assert_eq!(w.payload_bytes(), 2 + 3 + 3 + 2);
        let got = read_audio_packets(Bytes::from(w.finish().unwrap())).unwrap();
        assert_eq!(
            got,
            vec![
                vec![0x78, 1],
                SILENCE_FRAME.to_vec(),
                SILENCE_FRAME.to_vec(),
                vec![0x78, 2]
            ]
        );
    }

    #[test]
    fn packet_longer_than_255_bytes_round_trips() {
        let mut packet = vec![0x78];
        packet.extend((0..599).map(|i| (i % 251) as u8));
        let mut w = OggOpusWriter::new(1);
        w.push(&packet, 960).unwrap();
        let got = read_audio_packets(Bytes::from(w.finish().unwrap())).unwrap();
        assert_eq!(got, vec![packet]);
    }

    #[test]
    fn rejects_non_opus_ogg() {
        let mut pw = ogg::PacketWriter::new(Vec::new());
        pw.write_packet(b"Vorbis".to_vec(), 1, ogg::PacketWriteEndInfo::EndStream, 0)
            .unwrap();
        let bytes = Bytes::from(pw.into_inner());
        assert!(matches!(
            read_audio_packets(bytes),
            Err(OggOpusError::NotOpus)
        ));
    }

    #[test]
    fn empty_writer_finishes_with_one_silence_frame() {
        let w = OggOpusWriter::new(1);
        let bytes = w.finish().unwrap();
        let packets = read_all(bytes.clone());
        assert_eq!(packets.len(), 3);
        assert_eq!(packets[2].absgp_page(), 960);
        let got = read_audio_packets(Bytes::from(bytes)).unwrap();
        assert_eq!(got, vec![SILENCE_FRAME.to_vec()]);
    }
}
