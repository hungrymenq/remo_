#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    pub x: u32,
    pub y: u32,
    pub width: u16,
    pub height: u16,
}

impl Point {
    fn encode(self, bytes: &mut Vec<u8>) {
        bytes.extend_from_slice(&self.x.to_be_bytes());
        bytes.extend_from_slice(&self.y.to_be_bytes());
        bytes.extend_from_slice(&self.width.to_be_bytes());
        bytes.extend_from_slice(&self.height.to_be_bytes());
    }
}

pub fn touch(action: u8, point: Point) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(32);
    bytes.extend_from_slice(&[2, action]);
    bytes.extend_from_slice(&(u64::MAX - 1).to_be_bytes());
    point.encode(&mut bytes);
    bytes.extend_from_slice(
        &(if action == 0 || action == 2 {
            u16::MAX
        } else {
            0
        })
        .to_be_bytes(),
    );
    bytes.extend_from_slice(&[0; 8]);
    bytes
}

pub fn scroll(point: Point, x: f32, y: f32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(21);
    bytes.push(3);
    point.encode(&mut bytes);
    for delta in [x, y] {
        bytes.extend_from_slice(
            &((delta.clamp(-16.0, 16.0) * 2048.0).clamp(-32768.0, 32767.0) as i16).to_be_bytes(),
        );
    }
    bytes.extend_from_slice(&[0; 4]);
    bytes
}

pub fn key(code: u32, repeat: u32, meta: u32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(28);
    for (action, repeat) in [(0, repeat), (1, 0)] {
        bytes.extend_from_slice(&[0, action]);
        bytes.extend_from_slice(&code.to_be_bytes());
        bytes.extend_from_slice(&repeat.to_be_bytes());
        bytes.extend_from_slice(&meta.to_be_bytes());
    }
    bytes
}

pub fn display_power(on: bool) -> [u8; 2] {
    [10, u8::from(on)]
}

pub fn text(value: &str, paste: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    if paste || !value.bytes().all(|byte| matches!(byte, 32..=126)) {
        let length = value.floor_char_boundary(64 * 1024);
        bytes.extend_from_slice(&[9, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        bytes.extend_from_slice(&(length as u32).to_be_bytes());
        bytes.extend_from_slice(&value.as_bytes()[..length]);
    } else {
        // Тип 1 принимает до 300 байт обычного текста за сообщение.
        for chunk in value.as_bytes().chunks(300) {
            bytes.push(1);
            bytes.extend_from_slice(&(chunk.len() as u32).to_be_bytes());
            bytes.extend_from_slice(chunk);
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_power_matches_scrcpy_wire_format() {
        assert_eq!(display_power(false), [10, 0]);
        assert_eq!(display_power(true), [10, 1]);
    }

    #[test]
    fn clipboard_preserves_utf8_and_requests_paste() {
        let bytes = text("Привет", false);
        assert_eq!(&bytes[..14], &[9, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 12]);
        assert_eq!(&bytes[14..], "Привет".as_bytes());
        let long = text(&"ё".repeat(40_000), true);
        assert_eq!(long.len(), 14 + 65_536);
        assert!(std::str::from_utf8(&long[14..]).is_ok());
    }

    #[test]
    fn touch_encodes_rotated_frame_dimensions() {
        let point = Point {
            x: 640,
            y: 239,
            width: 1280,
            height: 480,
        };
        let bytes = touch(0, point);
        assert_eq!(bytes.len(), 32);
        assert_eq!(
            &bytes[..10],
            &[2, 0, 255, 255, 255, 255, 255, 255, 255, 254]
        );
        assert_eq!(
            &bytes[10..24],
            &[0, 0, 2, 128, 0, 0, 0, 239, 5, 0, 1, 224, 255, 255]
        );
        assert_eq!(&touch(1, point)[22..24], &[0, 0]);
    }
}
