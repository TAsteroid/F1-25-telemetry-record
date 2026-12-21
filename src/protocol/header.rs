/// Fixed byte size of the F1 25 / F1 26 `PacketHeader`.
pub const HEADER_SIZE: usize = 29;

/// Common UDP packet header present at the beginning of every F1 25 / F1 26 packet.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PacketHeader {
    pub packet_format: u16,
    pub game_year: u8,
    pub game_major_version: u8,
    pub game_minor_version: u8,
    pub packet_version: u8,
    pub packet_id: u8,
    pub session_uid: u64,
    pub session_time: f32,
    pub frame_identifier: u32,
    pub overall_frame_identifier: u32,
    pub player_car_index: u8,
    pub secondary_player_car_index: u8,
}

impl PacketHeader {
    pub fn parse(buf: &[u8]) -> Option<Self> {
        if buf.len() < HEADER_SIZE {
            return None;
        }
        Some(Self {
            packet_format: read_u16(buf, 0)?,
            game_year: buf[2],
            game_major_version: buf[3],
            game_minor_version: buf[4],
            packet_version: buf[5],
            packet_id: buf[6],
            session_uid: read_u64(buf, 7)?,
            session_time: read_f32(buf, 15)?,
            frame_identifier: read_u32(buf, 19)?,
            overall_frame_identifier: read_u32(buf, 23)?,
            player_car_index: buf[27],
            secondary_player_car_index: buf[28],
        })
    }
}

#[inline]
pub fn read_u8(buf: &[u8], offset: usize) -> Option<u8> {
    buf.get(offset).copied()
}

#[inline]
pub fn read_i8(buf: &[u8], offset: usize) -> Option<i8> {
    buf.get(offset).map(|&b| b as i8)
}

#[inline]
pub fn read_u16(buf: &[u8], offset: usize) -> Option<u16> {
    let bytes: [u8; 2] = buf.get(offset..offset + 2)?.try_into().ok()?;
    Some(u16::from_le_bytes(bytes))
}

#[inline]
pub fn read_i16(buf: &[u8], offset: usize) -> Option<i16> {
    let bytes: [u8; 2] = buf.get(offset..offset + 2)?.try_into().ok()?;
    Some(i16::from_le_bytes(bytes))
}

#[inline]
pub fn read_u32(buf: &[u8], offset: usize) -> Option<u32> {
    let bytes: [u8; 4] = buf.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

#[inline]
pub fn read_u64(buf: &[u8], offset: usize) -> Option<u64> {
    let bytes: [u8; 8] = buf.get(offset..offset + 8)?.try_into().ok()?;
    Some(u64::from_le_bytes(bytes))
}

#[inline]
pub fn read_f32(buf: &[u8], offset: usize) -> Option<f32> {
    let bytes: [u8; 4] = buf.get(offset..offset + 4)?.try_into().ok()?;
    Some(f32::from_le_bytes(bytes))
}
