//! The guest's clock, which the init sets by the host's.
//!
//! The x86_64 kernel reads the time from KVM once, as it starts. From there it
//! counts the timer's ticks, until it switches to KVM's clock some 50 ms
//! later. A guest gets no tick while a busy host doesn't run its vCPU, so its
//! clock stays behind by as long as that took, for the whole run. An arm64
//! kernel reads whole seconds, from a device.

use crate::linux;
use crate::protocol::{ProtocolError, ToGuest, ToHost};
use std::io::{Read, Write};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The longest that the host's answer may take. The host read its clock at
/// some moment in that time, so the guest's is at most half as far off.
const LONGEST: Duration = Duration::from_millis(500);

/// Sets the guest's clock by the host's, which it asks for on `channel`.
pub fn set(channel: &mut (impl Read + Write)) -> Result<(), ProtocolError> {
    let now = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
    };
    Ok(linux::step_clock(behind(channel, now)?)?)
}

/// How many microseconds the clock that `now` reads is behind the host's. An
/// answer that took longer than [`LONGEST`] says too little, so the guest asks
/// again.
fn behind(
    channel: &mut (impl Read + Write),
    mut now: impl FnMut() -> Duration,
) -> Result<i64, ProtocolError> {
    loop {
        let asked = now();
        ToHost::AskTime.write(channel)?;
        let Some(ToGuest::Time(host)) = ToGuest::read(channel)? else {
            return Err(ProtocolError::Malformed);
        };
        let took = now().saturating_sub(asked);
        if took <= LONGEST {
            let guest = asked + took / 2;
            return Ok(host.as_micros() as i64 - guest.as_micros() as i64);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    /// A host whose answers are `answers`, and what it was sent.
    struct Host {
        answers: io::Cursor<Vec<u8>>,
        asked: Vec<u8>,
    }

    impl Read for Host {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.answers.read(buffer)
        }
    }

    impl Write for Host {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.asked.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// What [`behind`] says of a guest whose clock reads `readings`, in
    /// milliseconds, when the host answers `answers`, and how often it asked.
    fn ask(readings: &[u64], answers: &[ToGuest]) -> (Result<i64, ProtocolError>, usize) {
        let mut wire = Vec::new();
        for answer in answers {
            answer.write(&mut wire).unwrap();
        }
        let mut host = Host {
            answers: io::Cursor::new(wire),
            asked: Vec::new(),
        };
        let mut readings = readings.iter().map(|&at| Duration::from_millis(at));
        let behind = behind(&mut host, || readings.next().unwrap());
        let mut asked = host.asked.as_slice();
        let mut times = 0;
        while let Some(message) = ToHost::read(&mut asked).unwrap() {
            assert_eq!(message, ToHost::AskTime);
            times += 1;
        }
        (behind, times)
    }

    fn time(milliseconds: u64) -> ToGuest {
        ToGuest::Time(Duration::from_millis(milliseconds))
    }

    #[test]
    fn the_host_read_its_clock_halfway_through_the_wait_for_its_answer() {
        let (behind, asked) = ask(&[1000, 1020], &[time(3510)]);
        assert_eq!((behind.unwrap(), asked), (2_500_000, 1));
        let (ahead, _) = ask(&[1000, 1500], &[time(250)]);
        assert_eq!(ahead.unwrap(), -1_000_000);
    }

    #[test]
    fn an_answer_that_took_too_long_is_asked_for_again() {
        let (behind, asked) = ask(&[1000, 1501, 2000, 2010], &[time(2000), time(4505)]);
        assert_eq!((behind.unwrap(), asked), (2_500_000, 2));
    }

    #[test]
    fn any_other_answer_is_refused() {
        for answers in [&[][..], &[ToGuest::Done]] {
            let (refused, _) = ask(&[1000, 1001], answers);
            assert!(
                matches!(refused, Err(ProtocolError::Malformed)),
                "{refused:?}"
            );
        }
    }
}
