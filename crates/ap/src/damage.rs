//! What a run's VMM says changed on the screen that it shares with a window.

use vmm::gpu::{DAMAGE, HEIGHT, Rect, WIDTH};

/// Reads the stream of damage messages, as [`vmm::gpu::DAMAGE`] says they
/// are, in pieces of any size. Each rectangle must have a pixel, and lie
/// inside the screen. It holds at most one message's bytes between reads,
/// and what it read comes back as one rectangle.
#[derive(Default)]
pub struct Damage {
    partial: Vec<u8>,
}

impl Damage {
    /// Reads `bytes`, and returns the smallest rectangle that holds each
    /// rectangle they finish, if they finish any, or why one is refused.
    pub fn read(&mut self, mut bytes: &[u8]) -> Result<Option<Rect>, String> {
        let mut changed: Option<Rect> = None;
        while !bytes.is_empty() {
            let take = (DAMAGE - self.partial.len()).min(bytes.len());
            self.partial.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
            let Ok(message) = <[u8; DAMAGE]>::try_from(&self.partial[..]) else {
                continue;
            };
            self.partial.clear();
            let field = |at: usize| u32::from_le_bytes(message[at..at + 4].try_into().unwrap());
            let rect = Rect {
                x: field(0),
                y: field(4),
                width: field(8),
                height: field(12),
            };
            let inside = |start: u32, len: u32, size: u32| {
                len > 0 && start.checked_add(len).is_some_and(|end| end <= size)
            };
            if !inside(rect.x, rect.width, WIDTH) || !inside(rect.y, rect.height, HEIGHT) {
                return Err(format!(
                    "a change of {} by {} at {}, {} isn't on the screen",
                    rect.width, rect.height, rect.x, rect.y
                ));
            }
            changed = Some(changed.map_or(rect, |changed| changed.union(rect)));
        }
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(x: u32, y: u32, width: u32, height: u32) -> Vec<u8> {
        [x, y, width, height]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect()
    }

    /// The position and the size of what `damage` reads in `bytes`.
    fn read(damage: &mut Damage, bytes: &[u8]) -> Result<Option<(u32, u32, u32, u32)>, String> {
        let changed = damage.read(bytes)?;
        Ok(changed.map(|rect| (rect.x, rect.y, rect.width, rect.height)))
    }

    #[test]
    fn damage_comes_back_as_the_rectangle_that_holds_each_change() {
        let mut damage = Damage::default();
        assert_eq!(read(&mut damage, &[]), Ok(None));
        assert_eq!(
            read(&mut damage, &message(1, 2, 3, 4)),
            Ok(Some((1, 2, 3, 4)))
        );
        let both = [message(10, 20, 5, 5), message(100, 0, 1, 1)].concat();
        assert_eq!(read(&mut damage, &both), Ok(Some((10, 0, 91, 25))));
        let screen = message(0, 0, WIDTH, HEIGHT);
        assert_eq!(read(&mut damage, &screen), Ok(Some((0, 0, WIDTH, HEIGHT))));
    }

    #[test]
    fn a_message_in_pieces_is_read_once_it_is_whole() {
        let mut damage = Damage::default();
        let whole = message(7, 8, 9, 10);
        for piece in whole[..DAMAGE - 1].chunks(5) {
            assert_eq!(read(&mut damage, piece), Ok(None));
        }
        let rest = [&whole[DAMAGE - 1..], &message(0, 0, 1, 1)[..3]].concat();
        assert_eq!(read(&mut damage, &rest), Ok(Some((7, 8, 9, 10))));
        assert_eq!(damage.partial.len(), 3, "it holds no more than a message");
    }

    #[test]
    fn a_change_with_no_pixel_or_off_the_screen_is_refused() {
        for refused in [
            message(0, 0, 0, 1),
            message(0, 0, 1, 0),
            message(WIDTH, 0, 1, 1),
            message(0, HEIGHT, 1, 1),
            message(1, 0, WIDTH, 1),
            message(0, 1, 1, HEIGHT),
            message(u32::MAX, 0, 2, 1),
            message(0, u32::MAX, 1, u32::MAX),
        ] {
            let mut damage = Damage::default();
            let read = damage.read(&[message(0, 0, 1, 1), refused.clone()].concat());
            assert!(
                read.as_ref()
                    .is_err_and(|reason| reason.contains("isn't on the screen")),
                "{refused:?}: {read:?}"
            );
        }
    }
}
